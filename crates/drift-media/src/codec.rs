use anyhow::{Result, anyhow};
use bytes::Bytes;
use openh264::decoder::Decoder;
use openh264::encoder::Encoder;
use openh264::formats::{YUVBuffer, YUVSource};
use openh264::nal_units;

use crate::convert::{compute_target_dims, rgba_to_i420_scaled, rgba8_to_xrgb_u32};

/// H.264 编码后的一帧 Annex-B 数据包。
#[derive(Debug, Clone)]
pub struct H264EncodedPacket {
    pub width: u16,
    pub height: u16,
    pub keyframe: bool,
    pub data: Bytes,
}

/// 解码后可直接交给窗口渲染的像素帧（`0x00RRGGBB`）。
#[derive(Debug, Clone)]
pub struct DecodedDisplayFrame {
    pub frame_id: u64,
    pub pts_us: u64,
    pub width: usize,
    pub height: usize,
    pub xrgb: Vec<u32>,
}

/// Phase 2 跨平台 H.264 Annex-B 编码器（后续 Phase 3 可无缝替换为 NVENC / MediaFoundation）。
pub struct H264Encoder {
    encoder: Encoder,
    max_width: usize,
    encoded_frames: u64,
}

impl H264Encoder {
    pub fn new(max_width: usize) -> Result<Self> {
        let encoder = Encoder::new().map_err(|e| anyhow!("failed to init openh264 encoder: {e}"))?;
        Ok(Self {
            encoder,
            max_width,
            encoded_frames: 0,
        })
    }

    /// 强制下一帧编码为 IDR 关键帧。
    pub fn force_keyframe(&mut self) {
        self.encoder.force_intra_frame();
    }

    /// 编码一帧 RGBA 画面为 H.264 Annex-B 码流。
    pub fn encode_rgba(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        force_idr: bool,
    ) -> Result<H264EncodedPacket> {
        let (dst_w, dst_h) = compute_target_dims(src_w, src_h, self.max_width);
        let yuv_bytes = rgba_to_i420_scaled(rgba, src_w, src_h, dst_w, dst_h);
        let yuv = YUVBuffer::from_vec(yuv_bytes, dst_w, dst_h);

        // 首帧、显式请求或每 60 帧定期插入关键帧，确保丢包后能快速恢复画面
        let is_periodic_idr = self.encoded_frames % 60 == 0;
        if force_idr || is_periodic_idr {
            self.encoder.force_intra_frame();
        }

        let bitstream = self
            .encoder
            .encode(&yuv)
            .map_err(|e| anyhow!("openh264 encode failed: {e}"))?;
        let data = bitstream.to_vec();
        let keyframe = force_idr || is_periodic_idr;
        self.encoded_frames += 1;

        Ok(H264EncodedPacket {
            width: dst_w as u16,
            height: dst_h as u16,
            keyframe,
            data: Bytes::from(data),
        })
    }
}

/// Phase 2 跨平台 H.264 Annex-B 解码器（后续 Phase 3 可无缝替换为 VideoToolbox / D3D11VA）。
pub struct H264Decoder {
    decoder: Decoder,
    rgba_scratch: Vec<u8>,
}

impl H264Decoder {
    pub fn new() -> Result<Self> {
        let decoder =
            Decoder::new().map_err(|e| anyhow!("failed to init openh264 decoder: {e}"))?;
        Ok(Self {
            decoder,
            rgba_scratch: Vec::new(),
        })
    }

    /// 解码一帧 H.264 Annex-B 码流为 `0x00RRGGBB` 缓冲。
    pub fn decode_to_display(
        &mut self,
        frame_id: u64,
        pts_us: u64,
        annex_b: &[u8],
    ) -> Result<Option<DecodedDisplayFrame>> {
        let mut last_dims = None;

        for nal in nal_units(annex_b) {
            if let Ok(Some(yuv)) = self.decoder.decode(nal) {
                let (w, h) = yuv.dimensions();
                let needed = w * h * 4;
                if self.rgba_scratch.len() != needed {
                    self.rgba_scratch.resize(needed, 0);
                }
                yuv.write_rgba8(&mut self.rgba_scratch);
                last_dims = Some((w, h));
            }
        }

        let Some((width, height)) = last_dims else {
            return Ok(None);
        };

        let mut xrgb = Vec::with_capacity(width * height);
        rgba8_to_xrgb_u32(&self.rgba_scratch, &mut xrgb);

        Ok(Some(DecodedDisplayFrame {
            frame_id,
            pts_us,
            width,
            height,
            xrgb,
        }))
    }
}
