pub mod hash;
pub mod v2;
pub mod video_caps;
pub use self::hash::{Sha256, feed_sha256_prefix};
pub use self::v2::{
    ALPN_V2, ControlProtocol, DATAGRAM_MOUSE_MOVE_LEN, DATAGRAM_MOUSE_MOVE_MAGIC, PROTO_V2_VERSION,
    V2Frame, decode_mouse_move_datagram, encode_mouse_move_datagram, read_control_frame,
    read_frame_v2, write_control_frame, write_frame_v2,
};
pub use self::video_caps::{
    CODEC_AV1, CODEC_H264, CODEC_HEVC, CODEC_I444_SHARPEN, ChromaMode, CursorShapeKind, DEFAULT_VIDEO_FPS, MAX_VIDEO_BITRATE_KBPS, MAX_VIDEO_FPS, MIN_VIDEO_FPS,
    VIDEO_CAP_AV1, VIDEO_CAP_CHROMA_444, VIDEO_CAP_CLIPBOARD_IMAGE, VIDEO_CAP_CURSOR_LAYER, VIDEO_CAP_EXCLUSIVE_VIRTUAL_DISPLAY, VIDEO_CAP_GOP_STREAM_V1, VIDEO_CAP_H264, VIDEO_CAP_HEVC,
    VIDEO_CAP_HIGH_FPS_120, VIDEO_CAP_VIRTUAL_DISPLAY_4K, VideoCodecKind, VideoNegotiationResult, negotiate_video_stream,
};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 远控桌面控制与视频流中性 ALPN（v1 JSON，保留向后兼容）。
pub const ALPN: &[u8] = b"/sync-media/v1";

/// 独立文件传输中性 ALPN（与画面/输入彻底隔离，避免大文件阻塞桌面帧）。
pub const ALPN_FILE: &[u8] = b"/sync-blob/v1";

/// 独立实时音频流中性 ALPN（与视频/文件彻底隔离，避免关键帧或大文件引起音频卡顿）。
pub const ALPN_AUDIO: &[u8] = b"/sync-stream/v1";

/// 旧版兼容 ALPN（仅被控端双栈监听以平滑兼容旧客户端，客户端默认不再发送）。
pub const ALPN_LEGACY: &[u8] = b"/meshdesk/v1";
pub const ALPN_FILE_LEGACY: &[u8] = b"/meshdesk/file/v1";
pub const ALPN_AUDIO_LEGACY: &[u8] = b"/meshdesk/audio/v1";

/// 返回被控端需要声明接受的全部 ALPN 列表（v2 二进制优先 + v1 中性 + 旧版兼容 ALPN）。
pub fn host_alpns() -> Vec<Vec<u8>> {
    vec![
        ALPN_V2.to_vec(),
        ALPN.to_vec(),
        ALPN_FILE.to_vec(),
        ALPN_AUDIO.to_vec(),
        ALPN_LEGACY.to_vec(),
        ALPN_FILE_LEGACY.to_vec(),
        ALPN_AUDIO_LEGACY.to_vec(),
    ]
}

/// 输入事件协议版本：0 = 仅旧版逻辑 KeyCode；1 = 支持 USB HID 物理扫描码、Text 回退与 ReleaseAll 防卡键。
pub const INPUT_PROTOCOL_V2_SCANCODE: u8 = 1;

/// 显示与视口协商协议版本：0 = 静态 StartStream；1 = 支持运行时动态视口与编码分辨率同步（SetViewport）。
pub const DISPLAY_PROTOCOL_V1_VIEWPORT: u8 = 1;

/// 显示与视口协商协议 V2：支持可选的被控端原生系统物理分辨率热切换与一键还原（RestoreHostDisplay）。
pub const DISPLAY_PROTOCOL_V2_HOST_MODE: u8 = 2;

/// 文件传输流分块大小（64 KiB）。
pub const FILE_CHUNK_SIZE: usize = 64 * 1024;

/// 单包音频数据最大长度（8 KiB，20ms IMA ADPCM 仅约 500 字节）。
const MAX_AUDIO_FRAME_LEN: usize = 8 * 1024;

/// 音频帧头固定字节长度：seq(8)+pts_us(8)+sample_rate(4)+channels(1)+codec(1)+payload_len(2) = 24B
pub const AUDIO_HEADER_LEN: usize = 24;
pub const AUDIO_CODEC_PCM_I16: u8 = 1;
pub const AUDIO_CODEC_ADPCM_IMA: u8 = 2;
/// 单条控制消息最大长度（512 KiB）。
const MAX_CONTROL_FRAME_LEN: usize = 512 * 1024;
/// 单帧视频数据包最大长度（8 MiB，兼容 4K 高码率 IDR 关键帧并防止 OOM）。
const MAX_VIDEO_FRAME_LEN: usize = 8 * 1024 * 1024;
/// 剪贴板文本/PNG 图片与聊天消息上限（图片分块 <= 192 KiB 远低于控制帧 512 KiB 限额）。
pub const MAX_CLIPBOARD_BYTES: usize = 256 * 1024;
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const CLIPBOARD_IMAGE_CHUNK_BYTES: usize = 192 * 1024;
pub const MAX_CHAT_BYTES: usize = 8 * 1024;

/// 视频帧头固定字节长度：
/// frame_id(8) + pts_us(8) + width(2) + height(2) + codec(1) + flags(1) + payload_len(4) = 26 bytes
pub const VIDEO_HEADER_LEN: usize = 26;
pub const FLAG_KEYFRAME: u8 = 1 << 0;
/// 视频帧采用 BT.709 Full-Range (0..=255) 编码；未置位时兼容旧版 BT.601 Studio-Range。
pub const FLAG_COLOR_BT709_FULL: u8 = 1 << 1;

/// 恒定时间字节比较，用于校验会话访问口令，避免时序侧信道。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 纯 Rust 流式 CRC32（IEEE 802.3），用于端到端文件完整性校验（零外部依赖）。
#[derive(Debug, Clone)]
pub struct Crc32 {
    state: u32,
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    pub fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.state ^= b as u32;
            for _ in 0..8 {
                let mask = (self.state & 1).wrapping_neg();
                self.state = (self.state >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
    }

    pub fn finalize(self) -> u32 {
        !self.state
    }
}

/// 节点操作系统类型（用于 Windows ↔ macOS 双向键鼠与滚轮自动适配）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformOs {
    Windows,
    Macos,
    Linux,
    #[default]
    Unknown,
}

impl PlatformOs {
    /// 返回当前编译目标对应的操作系统。
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::Macos
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            Self::Unknown
        }
    }

    /// 用于窗口标题栏的简短平台标识。
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Windows => "Win",
            Self::Macos => "Mac",
            Self::Linux => "Linux",
            Self::Unknown => "",
        }
    }
}

/// 跨平台鼠标按键定义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButtonKind {
    Left,
    Right,
    Middle,
}

/// 跨平台按键定义（覆盖常用字符与控制键，作为旧版协议与 Linux 回退键码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "val", rename_all = "snake_case")]
pub enum KeyCode {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Escape,
    Space,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Delete,
    Insert,
    CapsLock,
    PrintScreen,
    Pause,
    NumLock,
    ScrollLock,
    Shift,
    Control,
    Alt,
    Meta,
    F(u8),
}

/// 主控端回传给被控端的输入事件。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "input", rename_all = "snake_case")]
pub enum InputEvent {
    /// 归一化绝对坐标（0.0..=1.0），自动适配两端不同分辨率与缩放比
    MouseMove { x: f32, y: f32 },
    MouseButton {
        button: MouseButtonKind,
        pressed: bool,
    },
    MouseWheel { dx: i32, dy: i32 },
    /// 旧版逻辑按键事件（向后兼容 v0.1.6 及以下）
    Key { key: KeyCode, pressed: bool },
    /// 物理按键事件（USB HID Usage Page 0x07 键码优先，附可选逻辑键回退）
    PhysicalKey {
        hid: u16,
        pressed: bool,
        #[serde(default)]
        fallback: Option<KeyCode>,
    },
    /// 直接注入 Unicode 文本（用于输入法提交或非标准符号回退，不走快捷键链路）
    Text { text: String },
    /// 主控端失焦、切模式或重连前下发的全局防卡键释放指令
    ReleaseAll,
}

fn default_bitrate_kbps() -> u32 { 4000 }
fn default_scale_factor_x100() -> u16 { 100 }
fn default_vdd_w() -> u16 { 3840 }
fn default_vdd_h() -> u16 { 2160 }
fn default_vdd_hz() -> u16 { 60 }
fn default_true() -> bool { true }

/// 被控端当前显示器支持的桌面分辨率模式摘要（用于主控端手动分辨率列表与切换）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDisplayModeInfo {
    pub width: u16,
    pub height: u16,
    #[serde(default)]
    pub refresh_hz: u16,
    #[serde(default)]
    pub hidpi: bool,
}

/// 被控端桌面当前可用状态（用于区分正常桌面、锁屏/UAC 安全桌面与采图异常）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostDesktopState {
    #[default]
    Active,
    LockedOrSecureDesktop,
    CaptureUnavailable,
}

/// 控制双向流上的消息类型。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    /// 连通性/延迟探测请求
    Ping {
        seq: u64,
        sent_at_us: u64,
        payload: String,
    },
    /// 连通性/延迟探测响应
    Pong {
        seq: u64,
        sent_at_us: u64,
        payload: String,
        host_note: String,
    },
    /// 客户端请求开始推流
    StartStream {
        max_width: u16,
        fps: u8,
        #[serde(default = "default_bitrate_kbps")]
        bitrate_kbps: u32,
        #[serde(default)]
        monitor_index: usize,
        #[serde(default)]
        access_token: Option<String>,
        #[serde(default)]
        color_bt709_full: bool,
        /// 客户端支持的视频能力位掩码（`VIDEO_CAP_*`，向后兼容：旧端默认 0 = H.264/60fps/单帧流）
        #[serde(default)]
        video_caps: u32,
    },
    /// 访问口令校验失败或会话被拒绝
    AuthFailed { reason: String },
    /// 被控端返回实际协商后的画面参数
    StreamInfo {
        width: u16,
        height: u16,
        fps: u8,
        codec: String,
        screen_width: u16,
        screen_height: u16,
        #[serde(default)]
        monitor_index: usize,
        #[serde(default)]
        monitor_count: usize,
        #[serde(default)]
        host_os: PlatformOs,
        #[serde(default)]
        input_protocol_version: u8,
        #[serde(default)]
        display_protocol_version: u8,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        available_modes: Vec<RemoteDisplayModeInfo>,
        #[serde(default)] capture_width: u16,
        #[serde(default)] capture_height: u16,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        encoder_backend: String,
        #[serde(default)] video_caps: u32,
    },
    /// 客户端周期性反馈网络与解码指标，用于驱动被控端自适应码率/帧率（ABR）
    StreamFeedback {
        rtt_ms: f32,
        decoded_fps: u8,
        dropped_frames: u64,
        direct: bool,
    },
    /// 客户端请求切换被控端显示器（无需断线重连）
    SwitchMonitor { monitor_index: usize },
    /// 客户端请求立即发送关键帧（IDR），用于丢帧或重连快速恢复
    RequestKeyframe,
    /// 客户端请求唤醒被控端显示器并重建采图管线/补发关键帧
    WakeHost,
    /// 客户端请求向 Windows 被控端注入安全注意序列 SAS（Ctrl+Alt+Del，需 LocalSystem 服务）
    SendSas,
    /// 被控端上报当前桌面可用性状态（锁屏/安全桌面/恢复正常）
    HostStatus {
        state: HostDesktopState,
        #[serde(default)]
        message: String,
    },
    /// 双向剪贴板纯文本与 PNG 图片分块同步
    ClipboardText { text: String },
    ClipboardImageChunk { transfer_id: u32, total_bytes: u32, offset: u32, sha256: [u8; 32], data: Vec<u8> },
    ChatText { text: String },
    Input(InputEvent),
    /// 客户端通知被控端主控视口尺寸与动态编码宽度上限（向后兼容：仅对支持 DISPLAY_PROTOCOL_V1_VIEWPORT 的节点发送）
    SetViewport {
        logical_width: u16,
        logical_height: u16,
        #[serde(default = "default_scale_factor_x100")]
        scale_factor_x100: u16,
        encode_max_width: u16,
        #[serde(default)]
        request_host_mode_match: bool,
    },
    /// 客户端请求被控端立即还原原始物理显示器分辨率（仅对支持 DISPLAY_PROTOCOL_V2_HOST_MODE 的节点发送）
    RestoreHostDisplay,
    /// 客户端请求按需启用/关闭 4K 虚拟屏（exclusive = true 启用独占模式并在断连/退出时自动恢复物理屏）
    SetVirtualDisplay { enabled: bool, #[serde(default = "default_vdd_w")] width: u16, #[serde(default = "default_vdd_h")] height: u16, #[serde(default = "default_vdd_hz")] refresh_hz: u16, #[serde(default = "default_true")] exclusive: bool },
    /// 被控端下发的独立硬件光标位置与形态更新（仅向声明 `VIDEO_CAP_CURSOR_LAYER` 的客户端下发）
    CursorUpdate { x_norm: f32, y_norm: f32, #[serde(default = "default_true")] visible: bool, #[serde(default)] shape: CursorShapeKind },
    /// 客户端请求动态切换 4:4:4 色度锐化模式（仅对支持 `VIDEO_CAP_CHROMA_444` 的被控端生效）
    SetChromaMode { #[serde(default)] mode: ChromaMode },
}

/// 文件传输允许的最大相对目录嵌套深度。
pub const MAX_FILE_PATH_DEPTH: usize = 16;

/// 校验并规范化文件传输相对路径（支持 POSIX `/` 嵌套子目录，严格禁止路径穿越、反斜杠、驱动器前缀与临时后缀）。
pub fn sanitize_relative_path(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("invalid empty filename".to_string());
    }
    if trimmed.contains('\\') || trimmed.contains('\0') {
        return Err("path must use POSIX '/' separators and no null bytes".to_string());
    }
    if trimmed.starts_with('/') || trimmed.ends_with('/') {
        return Err("path must be relative without leading or trailing slash".to_string());
    }
    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err("path contains empty or traversal segment".to_string());
        }
        if seg.contains(':') {
            return Err("path segment must not contain drive or colon separator".to_string());
        }
        if seg.len() > 255 {
            return Err("path segment exceeds 255 bytes".to_string());
        }
        if seg.ends_with(".meshdesk.part") {
            return Err("path must not target internal .meshdesk.part file".to_string());
        }
        segments.push(seg);
        if segments.len() > MAX_FILE_PATH_DEPTH {
            return Err(format!("path exceeds maximum nesting depth of {MAX_FILE_PATH_DEPTH}"));
        }
    }
    Ok(segments.join("/"))
}

/// 独立文件传输协议（`ALPN_FILE`）请求头。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FileRequest {
    /// 上传本地文件到被控端共享目录（`resume = true` 时允许从已有 `.meshdesk.part` 断点续传）
    Push {
        filename: String,
        size: u64,
        #[serde(default)]
        access_token: Option<String>,
        #[serde(default)]
        resume: bool,
    },
    /// 从被控端共享目录下载文件（`offset > 0` 时请求断点续传）
    Pull {
        filename: String,
        #[serde(default)]
        access_token: Option<String>,
        #[serde(default)]
        offset: u64,
    },
    /// 列出被控端共享目录中的文件（`recursive = true` 时递归列出嵌套子目录）
    List {
        #[serde(default)]
        access_token: Option<String>,
        #[serde(default)]
        recursive: bool,
    },
}

/// 被控端共享目录文件条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteFileEntry {
    pub name: String,
    pub size: u64,
}

/// 独立文件传输协议（`ALPN_FILE`）响应帧。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FileResponse {
    /// 被控端已准备好从偏移 0 接收上传字节流
    Ready,
    /// 被控端存在有效未完成分片，请求客户端从 `offset` 字节处继续续传
    ResumeReady { offset: u64 },
    /// 被控端即将发送指定长度的文件字节流（`offset` 为本次续传起始偏移）
    FileMeta {
        filename: String,
        size: u64,
        #[serde(default)]
        offset: u64,
    },
    /// 共享目录文件列表
    ListResult {
        dir: String,
        files: Vec<RemoteFileEntry>,
    },
    /// 传输完成并附带校验值（crc32 为本次区间校验，sha256 为 0..size 全文件完整性校验）
    Done { bytes: u64, crc32: u32, saved_name: Option<String>, #[serde(default, skip_serializing_if = "Option::is_none")] sha256: Option<String> },
    /// 权限拒绝或 I/O 错误
    Error { message: String },
}

/// 独立音频协议（`ALPN_AUDIO`）握手请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioStartRequest {
    #[serde(default)]
    pub access_token: Option<String>,
}

/// 独立音频协议（`ALPN_AUDIO`）握手响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AudioStartResponse {
    Ready {
        sample_rate: u32,
        channels: u8,
        codec: u8,
    },
    Error {
        message: String,
    },
}

/// QUIC 单向音频流上每包（20ms）的前置二进制帧头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFrameHeader {
    pub seq: u64,
    pub pts_us: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub codec: u8,
    pub payload_len: u16,
}

impl AudioFrameHeader {
    pub fn encode(&self) -> [u8; AUDIO_HEADER_LEN] {
        let mut buf = [0u8; AUDIO_HEADER_LEN];
        buf[0..8].copy_from_slice(&self.seq.to_be_bytes());
        buf[8..16].copy_from_slice(&self.pts_us.to_be_bytes());
        buf[16..20].copy_from_slice(&self.sample_rate.to_be_bytes());
        buf[20] = self.channels;
        buf[21] = self.codec;
        buf[22..24].copy_from_slice(&self.payload_len.to_be_bytes());
        buf
    }

    pub fn decode(buf: &[u8; AUDIO_HEADER_LEN]) -> Self {
        Self {
            seq: u64::from_be_bytes(buf[0..8].try_into().unwrap()),
            pts_us: u64::from_be_bytes(buf[8..16].try_into().unwrap()),
            sample_rate: u32::from_be_bytes(buf[16..20].try_into().unwrap()),
            channels: buf[20],
            codec: buf[21],
            payload_len: u16::from_be_bytes(buf[22..24].try_into().unwrap()),
        }
    }
}

/// 写入一包完整的二进制音频数据（帧头 + 编码音频负载）。
pub async fn write_audio_frame<W>(
    writer: &mut W,
    header: &AudioFrameHeader,
    payload: &[u8],
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    if payload.len() > MAX_AUDIO_FRAME_LEN || payload.len() > u16::MAX as usize {
        bail!("audio frame too large: {} bytes", payload.len());
    }
    let mut hdr = *header;
    hdr.payload_len = payload.len() as u16;
    writer
        .write_all(&hdr.encode())
        .await
        .context("write audio header")?;
    writer
        .write_all(payload)
        .await
        .context("write audio payload")?;
    Ok(())
}

/// 从 QUIC 单向流读取一包完整的二进制音频数据。
pub async fn read_audio_frame<R>(reader: &mut R) -> Result<(AudioFrameHeader, Bytes)>
where
    R: AsyncRead + Unpin,
{
    let mut hdr_buf = [0u8; AUDIO_HEADER_LEN];
    reader
        .read_exact(&mut hdr_buf)
        .await
        .context("read audio header")?;
    let header = AudioFrameHeader::decode(&hdr_buf);
    let len = header.payload_len as usize;
    if len > MAX_AUDIO_FRAME_LEN {
        bail!("incoming audio frame exceeds limit: {len} bytes");
    }
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .context("read audio payload")?;
    Ok((header, Bytes::from(payload)))
}

/// QUIC 单向视频流上每帧的前置二进制帧头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameHeader {
    pub frame_id: u64,
    pub pts_us: u64,
    pub width: u16,
    pub height: u16,
    pub codec: u8,
    pub flags: u8,
    pub payload_len: u32,
}

impl VideoFrameHeader {
    pub fn is_keyframe(&self) -> bool {
        (self.flags & FLAG_KEYFRAME) != 0
    }

    pub fn is_bt709_full(&self) -> bool {
        (self.flags & FLAG_COLOR_BT709_FULL) != 0
    }

    pub fn encode(&self) -> [u8; VIDEO_HEADER_LEN] {
        let mut buf = [0u8; VIDEO_HEADER_LEN];
        buf[0..8].copy_from_slice(&self.frame_id.to_be_bytes());
        buf[8..16].copy_from_slice(&self.pts_us.to_be_bytes());
        buf[16..18].copy_from_slice(&self.width.to_be_bytes());
        buf[18..20].copy_from_slice(&self.height.to_be_bytes());
        buf[20] = self.codec;
        buf[21] = self.flags;
        buf[22..26].copy_from_slice(&self.payload_len.to_be_bytes());
        buf
    }

    pub fn decode(buf: &[u8; VIDEO_HEADER_LEN]) -> Self {
        Self {
            frame_id: u64::from_be_bytes(buf[0..8].try_into().unwrap()),
            pts_us: u64::from_be_bytes(buf[8..16].try_into().unwrap()),
            width: u16::from_be_bytes(buf[16..18].try_into().unwrap()),
            height: u16::from_be_bytes(buf[18..20].try_into().unwrap()),
            codec: buf[20],
            flags: buf[21],
            payload_len: u32::from_be_bytes(buf[22..26].try_into().unwrap()),
        }
    }
}

/// 写入一帧完整的二进制视频数据（帧头 + 编码码流），适合跑在每帧独立的 QUIC 单向流上。
pub async fn write_video_frame<W>(
    writer: &mut W,
    header: &VideoFrameHeader,
    payload: &[u8],
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    if payload.len() > MAX_VIDEO_FRAME_LEN {
        bail!("video frame too large: {} bytes", payload.len());
    }
    let mut hdr = *header;
    hdr.payload_len = payload.len() as u32;
    writer
        .write_all(&hdr.encode())
        .await
        .context("write video header")?;
    writer
        .write_all(payload)
        .await
        .context("write video payload")?;
    Ok(())
}

/// 从 QUIC 单向流读取一帧完整的二进制视频数据。
pub async fn read_video_frame<R>(reader: &mut R) -> Result<(VideoFrameHeader, Bytes)>
where
    R: AsyncRead + Unpin,
{
    let mut hdr_buf = [0u8; VIDEO_HEADER_LEN];
    reader
        .read_exact(&mut hdr_buf)
        .await
        .context("read video header")?;
    let header = VideoFrameHeader::decode(&hdr_buf);
    let len = header.payload_len as usize;
    if len > MAX_VIDEO_FRAME_LEN {
        bail!("incoming video frame exceeds limit: {len} bytes");
    }
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .context("read video payload")?;
    Ok((header, Bytes::from(payload)))
}

/// 以 4 字节大端长度前缀写入一条 JSON 控制帧。
pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(msg).context("serialize control message")?;
    if payload.len() > MAX_CONTROL_FRAME_LEN {
        bail!("control frame too large: {} bytes", payload.len());
    }
    let len = payload.len() as u32;
    writer
        .write_all(&len.to_be_bytes())
        .await
        .context("write frame length")?;
    writer
        .write_all(&payload)
        .await
        .context("write frame payload")?;
    writer.flush().await.context("flush frame")?;
    Ok(())
}

/// 读取一条带 4 字节大端长度前缀的 JSON 控制帧。
/// 对端正常关闭流时返回 `Ok(None)`。
pub async fn read_frame<R, T>(reader: &mut R) -> Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("read frame length"),
    }

    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_CONTROL_FRAME_LEN {
        bail!("incoming frame exceeds limit: {len} bytes");
    }

    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .context("read frame payload")?;

    let msg = serde_json::from_slice(&payload).context("deserialize control message")?;
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_info_deserializes_legacy_payload_without_host_os() {
        let legacy = br#"{"type":"stream_info","width":1280,"height":720,"fps":30,"codec":"h264","screen_width":1920,"screen_height":1080}"#;
        let msg: ControlMessage = serde_json::from_slice(legacy).expect("legacy stream_info");
        match msg {
            ControlMessage::StreamInfo {
                host_os,
                input_protocol_version,
                display_protocol_version,
                capture_width,
                capture_height,
                encoder_backend,
                ..
            } => {
                assert_eq!(host_os, PlatformOs::Unknown);
                assert_eq!(input_protocol_version, 0);
                assert_eq!(display_protocol_version, 0);
                assert_eq!(capture_width, 0);
                assert_eq!(capture_height, 0);
                assert!(encoder_backend.is_empty());
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn stream_info_roundtrips_host_os_and_protocol_versions() {
        let orig = ControlMessage::StreamInfo {
            width: 1920,
            height: 1080,
            fps: 30,
            codec: "h264".to_string(),
            screen_width: 1512,
            screen_height: 982,
            monitor_index: 0,
            monitor_count: 1,
            host_os: PlatformOs::Macos,
            input_protocol_version: INPUT_PROTOCOL_V2_SCANCODE,
            display_protocol_version: DISPLAY_PROTOCOL_V2_HOST_MODE,
            available_modes: vec![RemoteDisplayModeInfo {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                hidpi: true,
            }],
            capture_width: 3024,
            capture_height: 1964,
            encoder_backend: "macos-videotoolbox".to_string(),
            video_caps: VIDEO_CAP_H264 | VIDEO_CAP_HIGH_FPS_120 | VIDEO_CAP_GOP_STREAM_V1,
        };
        let json = serde_json::to_vec(&orig).expect("serialize");
        let parsed: ControlMessage = serde_json::from_slice(&json).expect("deserialize");
        match parsed {
            ControlMessage::StreamInfo {
                host_os,
                input_protocol_version,
                display_protocol_version,
                available_modes,
                capture_width,
                capture_height,
                encoder_backend,
                ..
            } => {
                assert_eq!(host_os, PlatformOs::Macos);
                assert_eq!(input_protocol_version, INPUT_PROTOCOL_V2_SCANCODE);
                assert_eq!(display_protocol_version, DISPLAY_PROTOCOL_V2_HOST_MODE);
                assert_eq!(available_modes.len(), 1);
                assert_eq!(available_modes[0].width, 1920);
                assert_eq!(capture_width, 3024);
                assert_eq!(capture_height, 1964);
                assert_eq!(encoder_backend, "macos-videotoolbox");
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn start_stream_and_video_header_bt709_flag_backward_compatible() {
        let legacy_start = br#"{"type":"start_stream","max_width":1280,"fps":30}"#;
        match serde_json::from_slice::<ControlMessage>(legacy_start).expect("legacy start_stream") {
            ControlMessage::StartStream {
                color_bt709_full,
                bitrate_kbps,
                ..
            } => {
                assert!(!color_bt709_full);
                assert_eq!(bitrate_kbps, 4000);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let hdr = VideoFrameHeader {
            frame_id: 7,
            pts_us: 1234,
            width: 2560,
            height: 1440,
            codec: CODEC_H264,
            flags: FLAG_KEYFRAME | FLAG_COLOR_BT709_FULL,
            payload_len: 512,
        };
        let decoded = VideoFrameHeader::decode(&hdr.encode());
        assert!(decoded.is_keyframe());
        assert!(decoded.is_bt709_full());

        let legacy_hdr = VideoFrameHeader {
            flags: FLAG_KEYFRAME,
            ..hdr
        };
        assert!(legacy_hdr.is_keyframe());
        assert!(!legacy_hdr.is_bt709_full());
    }

    #[test]
    fn set_viewport_roundtrips_and_defaults_optional_fields() {
        let minimal = br#"{"type":"set_viewport","logical_width":1440,"logical_height":900,"encode_max_width":1920}"#;
        match serde_json::from_slice::<ControlMessage>(minimal).expect("parse minimal set_viewport") {
            ControlMessage::SetViewport {
                logical_width,
                logical_height,
                scale_factor_x100,
                encode_max_width,
                request_host_mode_match,
            } => {
                assert_eq!(logical_width, 1440);
                assert_eq!(logical_height, 900);
                assert_eq!(scale_factor_x100, 100);
                assert_eq!(encode_max_width, 1920);
                assert!(!request_host_mode_match);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let full = ControlMessage::SetViewport {
            logical_width: 1512,
            logical_height: 982,
            scale_factor_x100: 200,
            encode_max_width: 2560,
            request_host_mode_match: true,
        };
        let encoded = serde_json::to_vec(&full).expect("serialize full set_viewport");
        match serde_json::from_slice::<ControlMessage>(&encoded).expect("parse full set_viewport") {
            ControlMessage::SetViewport {
                logical_width,
                logical_height,
                scale_factor_x100,
                encode_max_width,
                request_host_mode_match,
            } => {
                assert_eq!(logical_width, 1512);
                assert_eq!(logical_height, 982);
                assert_eq!(scale_factor_x100, 200);
                assert_eq!(encode_max_width, 2560);
                assert!(request_host_mode_match);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let restore_bytes = serde_json::to_vec(&ControlMessage::RestoreHostDisplay)
            .expect("serialize restore_host_display");
        assert!(matches!(
            serde_json::from_slice::<ControlMessage>(&restore_bytes)
                .expect("parse restore_host_display"),
            ControlMessage::RestoreHostDisplay
        ));

        let vdd_min = br#"{"type":"set_virtual_display","enabled":true}"#;
        match serde_json::from_slice::<ControlMessage>(vdd_min).expect("parse minimal set_virtual_display") {
            ControlMessage::SetVirtualDisplay { enabled, width, height, refresh_hz, exclusive } => {
                assert!(enabled);
                assert_eq!((width, height, refresh_hz), (3840, 2160, 60));
                assert!(exclusive);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn input_event_v2_physical_key_text_and_release_all_roundtrip() {
        let pk = ControlMessage::Input(InputEvent::PhysicalKey {
            hid: 0x06,
            pressed: true,
            fallback: Some(KeyCode::Char('c')),
        });
        let pk_json = serde_json::to_vec(&pk).expect("serialize physical_key");
        match serde_json::from_slice::<ControlMessage>(&pk_json).expect("parse physical_key") {
            ControlMessage::Input(InputEvent::PhysicalKey {
                hid,
                pressed,
                fallback,
            }) => {
                assert_eq!(hid, 0x06);
                assert!(pressed);
                assert_eq!(fallback, Some(KeyCode::Char('c')));
            }
            other => panic!("unexpected: {other:?}"),
        }

        let txt = ControlMessage::Input(InputEvent::Text {
            text: "你好MeshDesk".to_string(),
        });
        let txt_json = serde_json::to_vec(&txt).expect("serialize text");
        match serde_json::from_slice::<ControlMessage>(&txt_json).expect("parse text") {
            ControlMessage::Input(InputEvent::Text { text }) => assert_eq!(text, "你好MeshDesk"),
            other => panic!("unexpected: {other:?}"),
        }

        let rel = ControlMessage::Input(InputEvent::ReleaseAll);
        let rel_json = serde_json::to_vec(&rel).expect("serialize release_all");
        assert!(matches!(
            serde_json::from_slice::<ControlMessage>(&rel_json).expect("parse release_all"),
            ControlMessage::Input(InputEvent::ReleaseAll)
        ));
    }

    #[test]
    fn wake_host_and_host_status_roundtrip() {
        let wake = serde_json::to_vec(&ControlMessage::WakeHost).expect("serialize wake");
        assert!(matches!(
            serde_json::from_slice::<ControlMessage>(&wake).expect("parse wake"),
            ControlMessage::WakeHost
        ));

        let sas = serde_json::to_vec(&ControlMessage::SendSas).expect("serialize send_sas");
        assert!(matches!(
            serde_json::from_slice::<ControlMessage>(&sas).expect("parse send_sas"),
            ControlMessage::SendSas
        ));

        let status = ControlMessage::HostStatus {
            state: HostDesktopState::LockedOrSecureDesktop,
            message: "locked".to_string(),
        };
        let json = serde_json::to_vec(&status).expect("serialize status");
        match serde_json::from_slice::<ControlMessage>(&json).expect("parse status") {
            ControlMessage::HostStatus { state, message } => {
                assert_eq!(state, HostDesktopState::LockedOrSecureDesktop);
                assert_eq!(message, "locked");
            }
            other => panic!("unexpected message: {other:?}"),
        }

        let chat = ControlMessage::ChatText {
            text: "你好 MeshDesk".to_string(),
        };
        let chat_json = serde_json::to_vec(&chat).expect("serialize chat");
        match serde_json::from_slice::<ControlMessage>(&chat_json).expect("parse chat") {
            ControlMessage::ChatText { text } => assert_eq!(text, "你好 MeshDesk"),
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn sanitize_relative_path_allows_nested_and_blocks_traversal() {
        assert_eq!(sanitize_relative_path("report.pdf").unwrap(), "report.pdf");
        assert_eq!(
            sanitize_relative_path("docs/2026/q1/report.pdf").unwrap(),
            "docs/2026/q1/report.pdf"
        );
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../etc/passwd",
            "docs/../secret.txt",
            "/etc/passwd",
            "docs/",
            "docs//a.txt",
            "docs\\a.txt",
            "C:/Windows/win.ini",
            "foo.meshdesk.part",
            "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q.txt",
        ] {
            assert!(
                sanitize_relative_path(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn file_protocol_v2_fields_backward_compatible_with_v1() {
        let legacy_push = br#"{"op":"push","filename":"a.bin","size":1024}"#;
        match serde_json::from_slice::<FileRequest>(legacy_push).expect("legacy push") {
            FileRequest::Push { resume, .. } => assert!(!resume),
            other => panic!("unexpected: {other:?}"),
        }

        let legacy_pull = br#"{"op":"pull","filename":"a.bin"}"#;
        match serde_json::from_slice::<FileRequest>(legacy_pull).expect("legacy pull") {
            FileRequest::Pull { offset, .. } => assert_eq!(offset, 0),
            other => panic!("unexpected: {other:?}"),
        }

        let legacy_meta = br#"{"status":"file_meta","filename":"a.bin","size":1024}"#;
        match serde_json::from_slice::<FileResponse>(legacy_meta).expect("legacy meta") {
            FileResponse::FileMeta { offset, .. } => assert_eq!(offset, 0),
            other => panic!("unexpected: {other:?}"),
        }

        let resume_resp = serde_json::to_vec(&FileResponse::ResumeReady { offset: 65536 }).unwrap();
        match serde_json::from_slice::<FileResponse>(&resume_resp).expect("resume ready") {
            FileResponse::ResumeReady { offset } => assert_eq!(offset, 65536),
            other => panic!("unexpected: {other:?}"),
        }
        let legacy_done = br#"{"status":"done","bytes":10,"crc32":42,"saved_name":null}"#;
        match serde_json::from_slice::<FileResponse>(legacy_done).expect("legacy done") {
            FileResponse::Done { bytes: 10, crc32: 42, saved_name: None, sha256: None } => {}
            other => panic!("unexpected: {other:?}"),
        }
    }
}
