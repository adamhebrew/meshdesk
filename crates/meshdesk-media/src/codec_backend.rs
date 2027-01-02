//! Phase 2 硬件编解码后端抽象与工厂路由（macOS VideoToolbox / Windows Media Foundation 优先 + OpenH264 零故障回退）。
//!
//! - 通过 `MESHDESK_CODEC_BACKEND=auto|hw|sw` 控制后端选择（默认 `auto`）；
//! - macOS 优先启用 `VideoToolbox`，Windows 优先启用 `Media Foundation` GPU 硬件 MFT（NVENC / QSV / AMF），
//!   在无硬编环境（如无 GPU 虚拟化 CI 节点）自动无缝回退至 `OpenH264Software`；
//! - `AutoFallbackDecoder` 在首帧 SPS/PPS 触发硬解建链失败时原地切换至 `OpenH264` 并重解当前帧，零断流。

use std::time::Instant;

use anyhow::{Result, bail};
use meshdesk_proto::VideoCodecKind;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use tracing::warn;

use crate::codec::{H264Decoder, H264EncodedPacket, H264Encoder};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use crate::codec_fallback::{AutoFallbackDecoder, AutoFallbackEncoder};
use crate::convert::ColorSpace;
use crate::planar::PlanarFrameLayout;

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

    pub fn display_label(self) -> &'static str {
        match self {
            Self::OpenH264Software => "OpenH264 软件",
            Self::MacosVideoToolbox => "VideoToolbox 硬件",
            Self::WindowsMediaFoundation => "Media Foundation 硬件",
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::OpenH264Software => 0,
            Self::MacosVideoToolbox => 1,
            Self::WindowsMediaFoundation => 2,
        }
    }

    pub fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::MacosVideoToolbox,
            2 => Self::WindowsMediaFoundation,
            _ => Self::OpenH264Software,
        }
    }
}

/// 编解码后端选择策略（优先级：`MESHDESK_CODEC_BACKEND` 环境变量 > `meshdesk.toml` > `Auto`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodecBackendPreference {
    #[default]
    Auto,
    HardwareOnly,
    SoftwareOnly,
}

impl CodecBackendPreference {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sw" | "software" | "openh264" => Self::SoftwareOnly,
            "hw" | "hardware" | "vt" | "videotoolbox" | "mf" => Self::HardwareOnly,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::HardwareOnly => "hw",
            Self::SoftwareOnly => "sw",
        }
    }

    pub fn resolve(config_override: Option<&str>) -> Self {
        if let Ok(env_val) = std::env::var("MESHDESK_CODEC_BACKEND")
            && !env_val.trim().is_empty()
        {
            return Self::parse(&env_val);
        }
        if let Some(cfg_val) = config_override
            && !cfg_val.trim().is_empty()
        {
            return Self::parse(cfg_val);
        }
        Self::Auto
    }

    pub fn from_env() -> Self {
        Self::resolve(None)
    }
}

/// 编解码后端运行时能力描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodecBackendCapabilities {
    pub kind: CodecBackendKind,
    pub hardware_accelerated: bool,
    pub supports_bt709_full: bool,
    pub supports_dynamic_bitrate: bool,
    pub supports_hevc_hw: bool,
    pub max_fps: u8,
}

impl CodecBackendCapabilities {
    /// 导出可用于 `StartStream` / `StreamInfo` 握手的 `VIDEO_CAP_*` 位掩码。
    pub const fn to_video_caps_mask(self) -> u32 {
        let mut caps = meshdesk_proto::VIDEO_CAP_H264 | meshdesk_proto::VIDEO_CAP_GOP_STREAM_V1;
        if self.supports_hevc_hw {
            caps |= meshdesk_proto::VIDEO_CAP_HEVC;
        }
        if self.max_fps >= meshdesk_proto::MAX_VIDEO_FPS {
            caps |= meshdesk_proto::VIDEO_CAP_HIGH_FPS_120;
        }
        caps
    }
}

/// 按指定偏好探测当前平台首选可用后端（含 HEVC 硬编真实探测）。
pub fn detect_preferred_backend_for(pref: CodecBackendPreference) -> CodecBackendCapabilities {
    #[cfg(target_os = "macos")]
    if pref != CodecBackendPreference::SoftwareOnly
        && crate::codec_vt_enc::VtH264Encoder::with_settings(64, 1000, 30).is_ok()
    {
        let supports_hevc_hw = crate::codec_vt_enc::VtH264Encoder::with_codec(VideoCodecKind::Hevc, 64, 1000, 30).is_ok();
        return CodecBackendCapabilities {
            kind: CodecBackendKind::MacosVideoToolbox, hardware_accelerated: true,
            supports_bt709_full: true, supports_dynamic_bitrate: true, supports_hevc_hw,
            max_fps: meshdesk_proto::MAX_VIDEO_FPS,
        };
    }
    #[cfg(target_os = "windows")]
    if pref != CodecBackendPreference::SoftwareOnly
        && crate::codec_mf_enc::MfH264Encoder::with_settings(64, 1000, 30, ColorSpace::Bt709Full).is_ok()
    {
        let supports_hevc_hw = crate::codec_mf_enc::MfH264Encoder::with_codec(VideoCodecKind::Hevc, 64, 1000, 30, ColorSpace::Bt709Full).is_ok();
        return CodecBackendCapabilities {
            kind: CodecBackendKind::WindowsMediaFoundation, hardware_accelerated: true,
            supports_bt709_full: true, supports_dynamic_bitrate: true, supports_hevc_hw,
            max_fps: meshdesk_proto::MAX_VIDEO_FPS,
        };
    }
    let _ = pref;
    CodecBackendCapabilities {
        kind: CodecBackendKind::OpenH264Software,
        hardware_accelerated: false,
        supports_bt709_full: true,
        supports_dynamic_bitrate: true,
        supports_hevc_hw: false,
        max_fps: meshdesk_proto::DEFAULT_VIDEO_FPS,
    }
}

/// 探测当前平台首选可用后端（遵守 `MESHDESK_CODEC_BACKEND` 偏好）。
pub fn detect_preferred_backend() -> CodecBackendCapabilities {
    detect_preferred_backend_for(CodecBackendPreference::from_env())
}

/// 统一实时 H.264 / HEVC 编码后端接口。
pub trait VideoEncoderBackend: Send {
    fn backend_kind(&self) -> CodecBackendKind;
    fn codec_kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }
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
    fn encode_still_refinement_if_due(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        now: Instant,
    ) -> Result<Option<H264EncodedPacket>>;
}

/// 统一实时 H.264 / HEVC 解码后端接口（原地复用 RGBA8 缓冲，避免每帧堆分配）。
pub trait VideoDecoderBackend: Send {
    fn backend_kind(&self) -> CodecBackendKind;
    fn codec_kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }
    fn decode_to_rgba_reuse(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
        color_space: ColorSpace,
        out_rgba: &mut Vec<u8>,
    ) -> Result<Option<(usize, usize)>>;

    /// 原地解码为紧凑平面 YUV（NV12 / I420），供客户端 GPU Shader 零转色直渲。
    fn decode_to_planar_reuse(
        &mut self,
        _frame_id: u64,
        _annex_b: &[u8],
        _color_space: ColorSpace,
        _out_planar: &mut Vec<u8>,
    ) -> Result<Option<PlanarFrameLayout>> {
        Ok(None)
    }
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

    fn encode_still_refinement_if_due(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        now: Instant,
    ) -> Result<Option<H264EncodedPacket>> {
        H264Encoder::encode_still_refinement_if_due(self, rgba, src_w, src_h, now)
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

    fn decode_to_planar_reuse(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
        color_space: ColorSpace,
        out_planar: &mut Vec<u8>,
    ) -> Result<Option<PlanarFrameLayout>> {
        H264Decoder::decode_to_planar_with_color_reuse(
            self,
            frame_id,
            annex_b,
            color_space,
            out_planar,
        )
    }
}

/// 按当前平台与环境变量偏好创建实时 H.264 编码器（默认硬件优先、运行期异常自动回退软编）。
pub fn create_video_encoder(max_width: usize, bitrate_kbps: u32, fps: u8, color_space: ColorSpace) -> Result<Box<dyn VideoEncoderBackend>> {
    create_video_encoder_with_preference(max_width, bitrate_kbps, fps, color_space, CodecBackendPreference::from_env())
}

pub fn create_video_encoder_with_preference(max_width: usize, bitrate_kbps: u32, fps: u8, color_space: ColorSpace, pref: CodecBackendPreference) -> Result<Box<dyn VideoEncoderBackend>> {
    create_video_encoder_for_codec(max_width, bitrate_kbps, fps, color_space, pref, VideoCodecKind::H264)
}

/// 按协商编解码格式（H.264 / HEVC）与后端偏好创建实时编码器（HEVC 不可用时自动回退 H.264）。
pub fn create_video_encoder_for_codec(
    max_width: usize,
    bitrate_kbps: u32,
    fps: u8,
    color_space: ColorSpace,
    pref: CodecBackendPreference,
    codec: VideoCodecKind,
) -> Result<Box<dyn VideoEncoderBackend>> {
    let target = if codec == VideoCodecKind::Hevc { VideoCodecKind::Hevc } else { VideoCodecKind::H264 };
    #[cfg(target_os = "macos")]
    if pref != CodecBackendPreference::SoftwareOnly {
        match crate::codec_vt_enc::VtH264Encoder::with_codec(target, max_width, bitrate_kbps, fps) {
            Ok(vt) if pref == CodecBackendPreference::HardwareOnly => return Ok(Box::new(vt)),
            Ok(vt) => {
                return Ok(Box::new(AutoFallbackEncoder::new(Box::new(vt), max_width, bitrate_kbps, fps, color_space)));
            }
            Err(err) if target == VideoCodecKind::Hevc && pref != CodecBackendPreference::HardwareOnly => {
                warn!(%err, "macOS VideoToolbox HEVC unavailable; falling back to H.264");
                return create_video_encoder_for_codec(max_width, bitrate_kbps, fps, color_space, pref, VideoCodecKind::H264);
            }
            Err(err) if pref == CodecBackendPreference::HardwareOnly => return Err(err),
            Err(err) => warn!(%err, "macOS VideoToolbox encoder unavailable; falling back to OpenH264"),
        }
    }
    #[cfg(target_os = "windows")]
    if pref != CodecBackendPreference::SoftwareOnly {
        match crate::codec_mf_enc::MfH264Encoder::with_codec(target, max_width, bitrate_kbps, fps, color_space) {
            Ok(mf) if pref == CodecBackendPreference::HardwareOnly => return Ok(Box::new(mf)),
            Ok(mf) => {
                return Ok(Box::new(AutoFallbackEncoder::new(Box::new(mf), max_width, bitrate_kbps, fps, color_space)));
            }
            Err(err) if target == VideoCodecKind::Hevc && pref != CodecBackendPreference::HardwareOnly => {
                warn!(%err, "Windows Media Foundation HEVC unavailable; falling back to H.264");
                return create_video_encoder_for_codec(max_width, bitrate_kbps, fps, color_space, pref, VideoCodecKind::H264);
            }
            Err(err) if pref == CodecBackendPreference::HardwareOnly => return Err(err),
            Err(err) => warn!(%err, "Windows Media Foundation HW encoder unavailable; falling back to OpenH264"),
        }
    }
    let _ = (pref, target);
    Ok(Box::new(H264Encoder::with_settings_and_color(max_width, bitrate_kbps, fps, color_space)?))
}

/// 按当前平台与环境变量偏好创建实时 H.264 解码器（默认硬件优先、首帧异常自动回退软解）。
pub fn create_video_decoder() -> Result<Box<dyn VideoDecoderBackend>> {
    create_video_decoder_with_preference(CodecBackendPreference::from_env())
}

pub fn create_video_decoder_with_preference(
    pref: CodecBackendPreference,
) -> Result<Box<dyn VideoDecoderBackend>> {
    create_video_decoder_for_codec(pref, VideoCodecKind::H264)
}

/// 按实际流编解码格式（H.264 / HEVC）与后端偏好创建实时解码器。
pub fn create_video_decoder_for_codec(
    pref: CodecBackendPreference,
    codec: VideoCodecKind,
) -> Result<Box<dyn VideoDecoderBackend>> {
    #[cfg(target_os = "macos")]
    if pref != CodecBackendPreference::SoftwareOnly {
        match crate::codec_vt_dec::VtH264Decoder::with_codec(codec) {
            Ok(vt) if pref == CodecBackendPreference::HardwareOnly || codec != VideoCodecKind::H264 => {
                return Ok(Box::new(vt));
            }
            Ok(vt) => return Ok(Box::new(AutoFallbackDecoder::new(Box::new(vt)))),
            Err(err) if pref == CodecBackendPreference::HardwareOnly || codec != VideoCodecKind::H264 => {
                return Err(err);
            }
            Err(err) => warn!(%err, "macOS VideoToolbox decoder unavailable; falling back to OpenH264"),
        }
    }
    #[cfg(target_os = "windows")]
    if pref != CodecBackendPreference::SoftwareOnly {
        match crate::codec_mf_dec::MfH264Decoder::with_codec(codec) {
            Ok(mf) if pref == CodecBackendPreference::HardwareOnly || codec != VideoCodecKind::H264 => {
                return Ok(Box::new(mf));
            }
            Ok(mf) => return Ok(Box::new(AutoFallbackDecoder::new(Box::new(mf)))),
            Err(err) if pref == CodecBackendPreference::HardwareOnly || codec != VideoCodecKind::H264 => {
                return Err(err);
            }
            Err(err) => warn!(%err, "Windows Media Foundation HW decoder unavailable; falling back to OpenH264"),
        }
    }
    let _ = pref;
    if codec != VideoCodecKind::H264 {
        bail!("hardware decoder unavailable for codec {}", codec.as_str());
    }
    Ok(Box::new(H264Decoder::new()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_rgba(w: usize, h: usize, seed: u8) -> Vec<u8> {
        let mut buf = vec![0u8; w * h * 4];
        for (i, px) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = ((i.wrapping_mul(3) + seed as usize) & 0xFF) as u8;
            px[1] = ((i.wrapping_mul(5) + seed as usize) & 0xFF) as u8;
            px[2] = ((i.wrapping_mul(7) + seed as usize) & 0xFF) as u8;
            px[3] = 255;
        }
        buf
    }

    #[test]
    fn codec_preference_parse_and_kind_u8_roundtrip() {
        assert_eq!(CodecBackendPreference::parse("auto"), CodecBackendPreference::Auto);
        assert_eq!(CodecBackendPreference::parse("HW"), CodecBackendPreference::HardwareOnly);
        assert_eq!(CodecBackendPreference::parse("videotoolbox"), CodecBackendPreference::HardwareOnly);
        assert_eq!(CodecBackendPreference::parse("mf"), CodecBackendPreference::HardwareOnly);
        assert_eq!(CodecBackendPreference::parse("sw"), CodecBackendPreference::SoftwareOnly);
        assert_eq!(CodecBackendPreference::parse("openh264"), CodecBackendPreference::SoftwareOnly);
        assert_eq!(CodecBackendPreference::Auto.as_str(), "auto");
        assert_eq!(CodecBackendPreference::HardwareOnly.as_str(), "hw");
        assert_eq!(CodecBackendPreference::SoftwareOnly.as_str(), "sw");

        for kind in [
            CodecBackendKind::OpenH264Software,
            CodecBackendKind::MacosVideoToolbox,
            CodecBackendKind::WindowsMediaFoundation,
        ] {
            assert_eq!(CodecBackendKind::from_u8(kind.to_u8()), kind);
            assert!(!kind.display_label().is_empty());
        }
    }

    #[test]
    fn software_backend_implements_encoder_and_decoder_traits() {
        let mut enc = create_video_encoder_with_preference(
            320,
            1200,
            30,
            ColorSpace::Bt709Full,
            CodecBackendPreference::SoftwareOnly,
        )
        .expect("init sw encoder");
        let mut dec = create_video_decoder_with_preference(CodecBackendPreference::SoftwareOnly)
            .expect("init sw decoder");
        assert_eq!(enc.backend_kind(), CodecBackendKind::OpenH264Software);
        assert_eq!(dec.backend_kind(), CodecBackendKind::OpenH264Software);

        let rgba = synthetic_rgba(320, 180, 9);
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

        let mut planar_out = Vec::new();
        let layout = dec
            .decode_to_planar_reuse(2, &pkt.data, ColorSpace::Bt709Full, &mut planar_out)
            .expect("planar decode")
            .expect("planar layout");
        assert_eq!((layout.width, layout.height), (320, 180));
        assert_eq!(planar_out.len(), layout.total_bytes());
    }

    #[test]
    fn factory_auto_roundtrip_encodes_and_decodes_cleanly() {
        let caps = detect_preferred_backend();
        assert!(!caps.kind.as_str().is_empty());

        let mut enc = create_video_encoder_with_preference(
            320,
            1500,
            30,
            ColorSpace::Bt709Full,
            CodecBackendPreference::Auto,
        )
        .expect("auto encoder");
        let mut dec = create_video_decoder_with_preference(CodecBackendPreference::Auto)
            .expect("auto decoder");

        let mut out = Vec::new();
        for i in 1..=3u64 {
            let rgba = synthetic_rgba(320, 180, (i * 19) as u8);
            let pkt = enc
                .encode_rgba_if_changed(&rgba, 320, 180, i == 1)
                .expect("encode")
                .expect("packet");
            assert!(!pkt.data.is_empty());
            let dims = dec
                .decode_to_rgba_reuse(i, &pkt.data, ColorSpace::Bt709Full, &mut out)
                .expect("decode");
            assert_eq!(dims, Some((320, 180)));
            assert_eq!(out.len(), 320 * 180 * 4);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn videotoolbox_and_openh264_cross_interop_roundtrip() {
        let Ok(mut vt_enc) = crate::codec_vt_enc::VtH264Encoder::with_settings(320, 1500, 30) else {
            return;
        };
        let mut sw_dec = H264Decoder::new().expect("sw dec");
        let rgba = synthetic_rgba(320, 180, 42);
        let vt_pkt = vt_enc
            .encode_rgba_if_changed(&rgba, 320, 180, true)
            .expect("vt encode")
            .expect("vt packet");
        assert!(vt_pkt.keyframe);
        let mut sw_out = Vec::new();
        let sw_dims = sw_dec
            .decode_to_rgba_with_color_reuse(1, &vt_pkt.data, ColorSpace::Bt709Full, &mut sw_out)
            .expect("sw decode vt stream");
        assert_eq!(sw_dims, Some((320, 180)));

        // 反向验证：OpenH264 编码 -> Auto(VideoToolbox) 解码
        let mut sw_enc =
            H264Encoder::with_settings_and_color(320, 1500, 30, ColorSpace::Bt709Full)
                .expect("sw enc");
        let mut auto_dec = create_video_decoder_with_preference(CodecBackendPreference::Auto)
            .expect("auto dec");
        let sw_pkt = sw_enc
            .encode_rgba_if_changed(&rgba, 320, 180, true)
            .expect("sw encode")
            .expect("sw packet");
        let mut auto_out = Vec::new();
        let auto_dims = auto_dec
            .decode_to_rgba_reuse(1, &sw_pkt.data, ColorSpace::Bt709Full, &mut auto_out)
            .expect("auto decode sw stream");
        assert_eq!(auto_dims, Some((320, 180)));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn media_foundation_and_openh264_cross_interop_roundtrip() {
        let Ok(mut mf_enc) = crate::codec_mf_enc::MfH264Encoder::with_settings_sw_mft(
            320,
            1500,
            30,
            ColorSpace::Bt709Full,
        ) else {
            return;
        };
        let mut sw_dec = H264Decoder::new().expect("sw dec");
        let rgba = synthetic_rgba(320, 180, 77);
        let mf_pkt = mf_enc
            .encode_rgba_if_changed(&rgba, 320, 180, true)
            .expect("mf encode")
            .expect("mf packet");
        if !mf_pkt.data.is_empty() {
            let mut sw_out = Vec::new();
            let sw_dims = sw_dec
                .decode_to_rgba_with_color_reuse(1, &mf_pkt.data, ColorSpace::Bt709Full, &mut sw_out)
                .expect("sw decode mf stream");
            assert_eq!(sw_dims, Some((320, 180)));
        }

        if let Ok(mut mf_dec) = crate::codec_mf_dec::MfH264Decoder::new_sw_mft() {
            let mut sw_enc =
                H264Encoder::with_settings_and_color(320, 1500, 30, ColorSpace::Bt709Full)
                    .expect("sw enc");
            let sw_pkt = sw_enc
                .encode_rgba_if_changed(&rgba, 320, 180, true)
                .expect("sw encode")
                .expect("sw packet");
            let mut mf_out = Vec::new();
            let _ = mf_dec
                .decode_to_rgba_reuse(1, &sw_pkt.data, ColorSpace::Bt709Full, &mut mf_out)
                .expect("mf decode sw stream");
        }
    }

    #[test]
    fn hevc_factory_software_mode_falls_back_encoder_and_rejects_sw_hevc_decoder() {
        let enc = create_video_encoder_for_codec(
            320,
            1500,
            30,
            ColorSpace::Bt709Full,
            CodecBackendPreference::SoftwareOnly,
            VideoCodecKind::Hevc,
        )
        .expect("sw fallback encoder");
        assert_eq!(enc.backend_kind(), CodecBackendKind::OpenH264Software);
        assert_eq!(enc.codec_kind(), VideoCodecKind::H264);

        let dec = create_video_decoder_for_codec(
            CodecBackendPreference::SoftwareOnly,
            VideoCodecKind::Hevc,
        );
        assert!(dec.is_err(), "OpenH264 must not be used for HEVC streams");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn videotoolbox_hevc_encode_decode_roundtrip() {
        let Ok(mut enc) = crate::codec_vt_enc::VtH264Encoder::with_codec(
            VideoCodecKind::Hevc,
            320,
            1500,
            30,
        ) else {
            return;
        };
        assert_eq!(enc.codec_kind(), VideoCodecKind::Hevc);
        let mut dec = crate::codec_vt_dec::VtH264Decoder::with_codec(VideoCodecKind::Hevc)
            .expect("vt hevc dec");
        assert_eq!(dec.codec_kind(), VideoCodecKind::Hevc);
        let rgba = synthetic_rgba(320, 180, 91);
        let pkt = enc
            .encode_rgba_if_changed(&rgba, 320, 180, true)
            .expect("vt hevc encode")
            .expect("vt hevc packet");
        assert!(pkt.keyframe);
        assert!(crate::codec_fallback::has_valid_hevc_idr_with_param_sets(&pkt.data));
        let mut out = Vec::new();
        let dims = dec
            .decode_to_rgba_reuse(1, &pkt.data, ColorSpace::Bt709Full, &mut out)
            .expect("vt hevc decode");
        assert_eq!(dims, Some((320, 180)));
        assert_eq!(out.len(), 320 * 180 * 4);
    }
}
