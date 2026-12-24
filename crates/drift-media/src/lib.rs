pub mod abr;
pub mod audio;
pub mod capture;
pub mod clipboard;
pub mod codec;
pub mod convert;
pub mod freshness;
pub mod input;

use anyhow::Result;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

/// 支持的视频编码格式（后续按硬件能力自动协商）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

/// 跨网络传输的单帧编码数据包（走 QUIC 每帧独立单向流）。
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub codec: VideoCodec,
    pub pts_us: u64,
    pub keyframe: bool,
    pub payload: Bytes,
}

/// 当前平台首选的硬件解码与渲染后端（Phase 3 接入硬件管线时使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientMediaBackend {
    /// macOS: VideoToolbox 硬件解码 + Metal / IOSurface 零拷贝呈现
    MacOsVideoToolboxMetal,
    /// Windows: Media Foundation / D3D11VA 硬件解码 + Direct3D 11 共享纹理零拷贝呈现
    WindowsD3d11,
    /// 通用软件编解码回退（Phase 2 默认启用，保证零外部依赖跨平台可用）
    SoftwareOpenH264,
}

impl ClientMediaBackend {
    pub const fn current_hardware_target() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOsVideoToolboxMetal
        }
        #[cfg(target_os = "windows")]
        {
            Self::WindowsD3d11
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::SoftwareOpenH264
        }
    }
}

/// 跨平台视频解码器抽象。
pub trait VideoDecoder: Send {
    type OutputFrame;

    fn codec(&self) -> VideoCodec;
    fn decode(&mut self, frame: &EncodedFrame) -> Result<Option<Self::OutputFrame>>;
}

/// 跨平台帧呈现器抽象。
pub trait FramePresenter: Send {
    type InputFrame;

    fn present(&mut self, frame: Self::InputFrame) -> Result<()>;
}
