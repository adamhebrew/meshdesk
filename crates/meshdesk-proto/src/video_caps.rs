//! 视频编解码与高帧率/虚拟屏能力协商（Phase 1 4K@60/120fps 协议基座）。
//!
//! - 通过 `video_caps: u32` 位掩码在 `StartStream` / `StreamInfo` 握手阶段完成零破坏能力协商；
//! - 旧客户端缺省 `video_caps = 0` 自动降级为 H.264、最高 60 fps、每帧独立单向流，100% 向后兼容；
//! - 支持 HEVC 优先 + H.264 硬件/OpenH264 必然兜底、120 fps 高帧率解锁与 Per-GoP QUIC 单向流协商。

use serde::{Deserialize, Serialize};

/// 线协议视频编解码器 ID（写入 `VideoFrameHeader.codec`）。
pub const CODEC_H264: u8 = 1;
pub const CODEC_HEVC: u8 = 2;
pub const CODEC_AV1: u8 = 3;
/// 全色度无损 4:4:4 平面锐化帧（`I444` + PackBits RLE，不中断硬件 4:2:0 解码器会话）。
pub const CODEC_I444_SHARPEN: u8 = 4;

/// 视频帧率与码率边界常量。
pub const MIN_VIDEO_FPS: u8 = 5;
pub const DEFAULT_VIDEO_FPS: u8 = 60;
pub const MAX_VIDEO_FPS: u8 = 120;
pub const MAX_VIDEO_BITRATE_KBPS: u32 = 100_000;

/// 视频链路能力协商位掩码（`StartStream.video_caps` / `StreamInfo.video_caps`）。
pub const VIDEO_CAP_H264: u32 = 1 << 0;
pub const VIDEO_CAP_HEVC: u32 = 1 << 1;
pub const VIDEO_CAP_AV1: u32 = 1 << 2;
pub const VIDEO_CAP_HIGH_FPS_120: u32 = 1 << 3;
pub const VIDEO_CAP_VIRTUAL_DISPLAY_4K: u32 = 1 << 4;
pub const VIDEO_CAP_EXCLUSIVE_VIRTUAL_DISPLAY: u32 = 1 << 5;
pub const VIDEO_CAP_GOP_STREAM_V1: u32 = 1 << 6;
/// 独立硬件光标层能力：被控端通过控制流下发轻量 `CursorUpdate`，主控端零延迟本地渲染。
pub const VIDEO_CAP_CURSOR_LAYER: u32 = 1 << 7;
/// 全色度 4:4:4 静止自动锐化与手动 4:4:4 模式能力（消除 4K 小字红蓝彩边模糊）。
pub const VIDEO_CAP_CHROMA_444: u32 = 1 << 8;
/// 双向剪贴板 PNG 图片分块同步能力（向后兼容：旧端未声明此位时仅同步文本）。
pub const VIDEO_CAP_CLIPBOARD_IMAGE: u32 = 1 << 9;

/// 色度子采样与 4:4:4 文字锐化模式（由主控端工具栏动态切换，默认 `AutoSmart`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChromaMode {
    /// 智能混编：运动画面走硬件 4:2:0（60~120fps），静止 300ms 后自动补发 1 帧无损 4:4:4 锐化帧。
    #[default]
    AutoSmart,
    /// 全时 4:4:4：每次画面变更优先发送无损 4:4:4 锐化帧（超预算复杂画面自动回退 4:2:0）。
    Always444,
    /// 省流 4:2:0：仅使用硬件/软件 4:2:0 视频流，不发送 4:4:4 锐化帧。
    Standard420,
}

impl ChromaMode {
    pub const fn to_wire_u8(self) -> u8 {
        match self {
            Self::AutoSmart => 0,
            Self::Always444 => 1,
            Self::Standard420 => 2,
        }
    }

    pub const fn from_wire_u8(id: u8) -> Self {
        match id {
            1 => Self::Always444,
            2 => Self::Standard420,
            _ => Self::AutoSmart,
        }
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::AutoSmart => "智能 4:4:4",
            Self::Always444 => "全时 4:4:4",
            Self::Standard420 => "省流 4:2:0",
        }
    }
}

/// 独立硬件光标形态枚举（由被控端实时采样并下发至主控端零延迟本地渲染）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorShapeKind {
    #[default]
    Default,
    Text,
    Pointer,
    Move,
    ResizeNs,
    ResizeEw,
    ResizeNesw,
    ResizeNwse,
    Crosshair,
    Wait,
    NotAllowed,
    Hidden,
}

impl CursorShapeKind {
    pub const fn to_wire_u8(self) -> u8 {
        match self {
            Self::Default => 0,
            Self::Text => 1,
            Self::Pointer => 2,
            Self::Move => 3,
            Self::ResizeNs => 4,
            Self::ResizeEw => 5,
            Self::ResizeNesw => 6,
            Self::ResizeNwse => 7,
            Self::Crosshair => 8,
            Self::Wait => 9,
            Self::NotAllowed => 10,
            Self::Hidden => 11,
        }
    }

    pub const fn from_wire_u8(id: u8) -> Self {
        match id {
            1 => Self::Text,
            2 => Self::Pointer,
            3 => Self::Move,
            4 => Self::ResizeNs,
            5 => Self::ResizeEw,
            6 => Self::ResizeNesw,
            7 => Self::ResizeNwse,
            8 => Self::Crosshair,
            9 => Self::Wait,
            10 => Self::NotAllowed,
            11 => Self::Hidden,
            _ => Self::Default,
        }
    }
}

/// 支持的视频编解码格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodecKind {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl VideoCodecKind {
    pub const fn wire_id(self) -> u8 {
        match self {
            Self::H264 => CODEC_H264,
            Self::Hevc => CODEC_HEVC,
            Self::Av1 => CODEC_AV1,
        }
    }

    pub const fn from_wire_id(id: u8) -> Self {
        match id {
            CODEC_HEVC => Self::Hevc,
            CODEC_AV1 => Self::Av1,
            _ => Self::H264,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hevc" | "h265" | "h.265" => Self::Hevc,
            "av1" => Self::Av1,
            _ => Self::H264,
        }
    }
}

/// 握手协商后的确定性视频推流方案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoNegotiationResult {
    pub codec: VideoCodecKind,
    pub fps: u8,
    pub bitrate_kbps: u32,
    pub gop_stream_enabled: bool,
    pub high_fps_enabled: bool,
    pub negotiated_caps: u32,
}

impl VideoNegotiationResult {
    pub const fn cursor_layer_enabled(&self) -> bool {
        (self.negotiated_caps & VIDEO_CAP_CURSOR_LAYER) != 0
    }

    pub const fn chroma_444_enabled(&self) -> bool {
        (self.negotiated_caps & VIDEO_CAP_CHROMA_444) != 0
    }
}

/// 基于主控端与被控端能力位掩码执行确定性视频链路协商：
/// - 若 `client_caps == 0`（旧版客户端），强制回退 H.264、最高 60 fps、关闭 Per-GoP 流；
/// - 若双方均声明 `VIDEO_CAP_HEVC`，优先选用 HEVC，否则必然回退至 H.264；
/// - 仅当双方均声明 `VIDEO_CAP_HIGH_FPS_120` 时解锁 61..=120 fps，否则上限保持 60 fps。
pub fn negotiate_video_stream(
    client_caps: u32,
    host_caps: u32,
    requested_fps: u8,
    requested_bitrate_kbps: u32,
) -> VideoNegotiationResult {
    if client_caps == 0 {
        return VideoNegotiationResult {
            codec: VideoCodecKind::H264,
            fps: requested_fps.clamp(MIN_VIDEO_FPS, DEFAULT_VIDEO_FPS),
            bitrate_kbps: requested_bitrate_kbps.min(MAX_VIDEO_BITRATE_KBPS),
            gop_stream_enabled: false,
            high_fps_enabled: false,
            negotiated_caps: VIDEO_CAP_H264,
        };
    }

    let eff_client = client_caps | VIDEO_CAP_H264;
    let eff_host = host_caps | VIDEO_CAP_H264;
    let shared = eff_client & eff_host;

    let codec = if (shared & VIDEO_CAP_HEVC) != 0 {
        VideoCodecKind::Hevc
    } else {
        VideoCodecKind::H264
    };
    let high_fps_enabled = (shared & VIDEO_CAP_HIGH_FPS_120) != 0;
    let max_fps = if high_fps_enabled {
        MAX_VIDEO_FPS
    } else {
        DEFAULT_VIDEO_FPS
    };
    let fps = requested_fps.clamp(MIN_VIDEO_FPS, max_fps);
    let gop_stream_enabled = (shared & VIDEO_CAP_GOP_STREAM_V1) != 0;

    VideoNegotiationResult {
        codec,
        fps,
        bitrate_kbps: requested_bitrate_kbps.min(MAX_VIDEO_BITRATE_KBPS),
        gop_stream_enabled,
        high_fps_enabled,
        negotiated_caps: shared,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_codec_kind_roundtrips_wire_id_and_str() {
        for kind in [VideoCodecKind::H264, VideoCodecKind::Hevc, VideoCodecKind::Av1] {
            assert_eq!(VideoCodecKind::from_wire_id(kind.wire_id()), kind);
            assert_eq!(VideoCodecKind::from_str_lossy(kind.as_str()), kind);
        }
        assert_eq!(VideoCodecKind::from_str_lossy("H.265"), VideoCodecKind::Hevc);
        assert_eq!(VideoCodecKind::from_wire_id(99), VideoCodecKind::H264);
    }

    #[test]
    fn negotiate_video_stream_falls_back_cleanly_for_legacy_and_mismatched_peers() {
        let host_full =
            VIDEO_CAP_H264 | VIDEO_CAP_HEVC | VIDEO_CAP_HIGH_FPS_120 | VIDEO_CAP_GOP_STREAM_V1;

        // 1) 旧版客户端 (client_caps == 0)：回退 H.264 / 60fps / 关闭 Per-GoP 流
        let legacy = negotiate_video_stream(0, host_full, 120, 40_000);
        assert_eq!(legacy.codec, VideoCodecKind::H264);
        assert_eq!(legacy.fps, 60);
        assert!(!legacy.gop_stream_enabled);
        assert!(!legacy.high_fps_enabled);

        // 2) 双方均支持 HEVC + 120fps + Per-GoP
        let full = negotiate_video_stream(host_full, host_full, 120, 60_000);
        assert_eq!(full.codec, VideoCodecKind::Hevc);
        assert_eq!(full.fps, 120);
        assert!(full.gop_stream_enabled);
        assert!(full.high_fps_enabled);
        assert_eq!(full.bitrate_kbps, 60_000);

        // 3) 仅一端支持 HEVC（如无硬编环境）：自动安全回退 H.264，仍保留 120fps 与 Per-GoP
        let h264_only_host = VIDEO_CAP_H264 | VIDEO_CAP_HIGH_FPS_120 | VIDEO_CAP_GOP_STREAM_V1;
        let fallback = negotiate_video_stream(host_full, h264_only_host, 120, 150_000);
        assert_eq!(fallback.codec, VideoCodecKind::H264);
        assert_eq!(fallback.fps, 120);
        assert!(fallback.gop_stream_enabled);
        assert_eq!(fallback.bitrate_kbps, MAX_VIDEO_BITRATE_KBPS);

        // 4) 客户端仅支持 60fps 时，被控端不会推送超过 60fps
        let cap60 = negotiate_video_stream(VIDEO_CAP_H264 | VIDEO_CAP_GOP_STREAM_V1, host_full, 120, 20_000);
        assert_eq!(cap60.fps, 60);
        assert!(!cap60.high_fps_enabled);
        assert!(cap60.gop_stream_enabled);
        assert!(!cap60.cursor_layer_enabled());

        // 5) 双方声明独立硬件光标层时开启光标通道
        let cursor_both = negotiate_video_stream(
            VIDEO_CAP_H264 | VIDEO_CAP_CURSOR_LAYER,
            host_full | VIDEO_CAP_CURSOR_LAYER,
            60,
            20_000,
        );
        assert!(cursor_both.cursor_layer_enabled());
    }

    #[test]
    fn cursor_shape_kind_roundtrips_wire_u8() {
        for shape in [
            CursorShapeKind::Default,
            CursorShapeKind::Text,
            CursorShapeKind::Pointer,
            CursorShapeKind::Move,
            CursorShapeKind::ResizeNs,
            CursorShapeKind::ResizeEw,
            CursorShapeKind::ResizeNesw,
            CursorShapeKind::ResizeNwse,
            CursorShapeKind::Crosshair,
            CursorShapeKind::Wait,
            CursorShapeKind::NotAllowed,
            CursorShapeKind::Hidden,
        ] {
            assert_eq!(CursorShapeKind::from_wire_u8(shape.to_wire_u8()), shape);
        }
        assert_eq!(CursorShapeKind::from_wire_u8(255), CursorShapeKind::Default);
    }

    #[test]
    fn chroma_mode_roundtrips_wire_u8_and_negotiates_cap() {
        for mode in [ChromaMode::AutoSmart, ChromaMode::Always444, ChromaMode::Standard420] {
            assert_eq!(ChromaMode::from_wire_u8(mode.to_wire_u8()), mode);
        }
        assert_eq!(ChromaMode::from_wire_u8(99), ChromaMode::AutoSmart);
        let both = negotiate_video_stream(
            VIDEO_CAP_H264 | VIDEO_CAP_CHROMA_444,
            VIDEO_CAP_H264 | VIDEO_CAP_CHROMA_444,
            60,
            20_000,
        );
        assert!(both.chroma_444_enabled());
        let legacy = negotiate_video_stream(0, VIDEO_CAP_H264 | VIDEO_CAP_CHROMA_444, 60, 20_000);
        assert!(!legacy.chroma_444_enabled());
    }
}
