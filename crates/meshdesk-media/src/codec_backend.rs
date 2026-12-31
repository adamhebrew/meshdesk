//! Phase 2 硬件编解码后端抽象接缝（零外部 FFI 耦合，默认平滑运行 OpenH264 软编软解）。
//!
//! 后续接入 macOS VideoToolbox（`VTCompressionSession` / `VTDecompressionSession`）或
//! Windows Media Foundation（`IMFSinkWriter` / `IMFTransform`）时，仅需实现本模块
//! trait 并在探测失败时回退至 `OpenH264Software`，无需改动 `video_pipeline` 与 `session/worker`。

use anyhow::Result;

use crate::codec::{H264Decoder, H264EncodedPacket, H264Encoder};
use crate::convert::ColorSpace;

/// 支持的视频编解码后端类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecBackendKind {
    OpenH264Software,
    MacosVideoToolbox,
    WindowsMediaFoundation,
}

impl CodecBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenH264Software => "openh264-sw",
            Self::MacosVideoToolbox => "macos-videotoolbox",
            Self::WindowsMediaFoundation => "windows-media-foundation",
        }
    }
}

/// 编解码后端运行时能力描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodecBackendCapabilities {
    pub kind: CodecBackendKind,
    pub hardware_accelerated: bool,
    pub supports_bt709_full: bool,
    pub supports_dynamic_bitrate: bool,
}

/// 探测当前平台首选可用后端；在 Phase 2 硬件后端尚未启用前稳定返回 `OpenH264Software`。
pub fn detect_preferred_backend() -> CodecBackendCapabilities {
    CodecBackendCapabilities {
        kind: CodecBackendKind::OpenH264Software,
        hardware_accelerated: false,
        supports_bt709_full: true,
        supports_dynamic_bitrate: true,
    }
}

/// 统一实时 H.264 编码后端接口。
pub trait VideoEncoderBackend: Send {
    fn backend_kind(&self) -> CodecBackendKind;
    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u8) -> Result<()>;
    fn set_max_width(&mut self, max_width: usize) -> bool;
    fn force_keyframe(&mut self);
    fn encode_rgba_if_changed(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        force_idr: bool,
    ) -> Result<Option<H264EncodedPacket>>;
}

/// 统一实时 H.264 解码后端接口（原地复用 RGBA8 缓冲，避免每帧堆分配）。
pub trait VideoDecoderBackend: Send {
    fn backend_kind(&self) -> CodecBackendKind;
    fn decode_to_rgba_reuse(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
        color_space: ColorSpace,
        out_rgba: &mut Vec<u8>,
    ) -> Result<Option<(usize, usize)>>;
}

impl VideoEncoderBackend for H264Encoder {
    fn backend_kind(&self) -> CodecBackendKind {
        CodecBackendKind::OpenH264Software
    }

    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u8) -> Result<()> {
        H264Encoder::reconfigure(self, bitrate_kbps, fps)
    }

    fn set_max_width(&mut self, max_width: usize) -> bool {
        H264Encoder::set_max_width(self, max_width)
    }

    fn force_keyframe(&mut self) {
        H264Encoder::force_keyframe(self);
    }

    fn encode_rgba_if_changed(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        force_idr: bool,
    ) -> Result<Option<H264EncodedPacket>> {
        H264Encoder::encode_rgba_if_changed(self, rgba, src_w, src_h, force_idr)
    }
}

impl VideoDecoderBackend for H264Decoder {
    fn backend_kind(&self) -> CodecBackendKind {
        CodecBackendKind::OpenH264Software
    }

    fn decode_to_rgba_reuse(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
        color_space: ColorSpace,
        out_rgba: &mut Vec<u8>,
    ) -> Result<Option<(usize, usize)>> {
        H264Decoder::decode_to_rgba_with_color_reuse(self, frame_id, annex_b, color_space, out_rgba)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn software_backend_implements_encoder_and_decoder_traits() {
        let caps = detect_preferred_backend();
        assert_eq!(caps.kind, CodecBackendKind::OpenH264Software);
        assert_eq!(caps.kind.as_str(), "openh264-sw");
        assert!(caps.supports_bt709_full);

        let mut enc: Box<dyn VideoEncoderBackend> = Box::new(
            H264Encoder::with_settings_and_color(320, 1200, 30, ColorSpace::Bt709Full)
                .expect("init encoder"),
        );
        let mut dec: Box<dyn VideoDecoderBackend> =
            Box::new(H264Decoder::new().expect("init decoder"));
        assert_eq!(enc.backend_kind(), CodecBackendKind::OpenH264Software);
        assert_eq!(dec.backend_kind(), CodecBackendKind::OpenH264Software);

        let rgba = vec![120u8; 320 * 180 * 4];
        let pkt = enc
            .encode_rgba_if_changed(&rgba, 320, 180, true)
            .expect("encode")
            .expect("packet");
        let mut out = Vec::new();
        let dims = dec
            .decode_to_rgba_reuse(1, &pkt.data, ColorSpace::Bt709Full, &mut out)
            .expect("decode");
        assert_eq!(dims, Some((320, 180)));
        assert_eq!(out.len(), 320 * 180 * 4);
    }
}
