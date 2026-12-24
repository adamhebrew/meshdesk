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

/// 跨网络传输的单帧编码数据包（Phase 2 走 QUIC 单向流或 Datagram）。
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub codec: VideoCodec,
    pub pts_us: u64,
    pub keyframe: bool,
    pub payload: Bytes,
}

/// 当前平台首选的硬件解码与渲染后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientMediaBackend {
    /// macOS: VideoToolbox 硬件解码 + Metal / IOSurface 零拷贝呈现
    MacOsVideoToolboxMetal,
    /// Windows: Media Foundation / D3D11VA 硬件解码 + Direct3D 11 共享纹理零拷贝呈现
    WindowsD3d11,
    /// 其他平台回退占位
    SoftwareFallback,
}

impl ClientMediaBackend {
    pub const fn current() -> Self {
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
            Self::SoftwareFallback
        }
    }
}

/// 跨平台视频解码器抽象（Phase 2 分别实现 Windows D3D11VA 与 macOS VideoToolbox）。
pub trait VideoDecoder: Send {
    type OutputFrame;

    fn codec(&self) -> VideoCodec;
    fn decode(&mut self, frame: &EncodedFrame) -> Result<Option<Self::OutputFrame>>;
}

/// 跨平台帧呈现器抽象（Phase 2 分别实现 Windows DXGI/D3D11 与 macOS Metal）。
pub trait FramePresenter: Send {
    type InputFrame;

    fn present(&mut self, frame: Self::InputFrame) -> Result<()>;
}
