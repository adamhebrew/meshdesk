//! 远控会话与文件传输会话的无头状态模型（零 GUI / 零网络依赖）。

use std::collections::VecDeque;
use std::path::PathBuf;

use meshdesk_proto::{ChromaMode, CursorShapeKind};

/// 单进程多标签会话唯一标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

/// 远控画质预设（直接映射到编码最大宽度与码率策略）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityPreset {
    /// 原生 4K / Retina 直出（max_width = 0）
    #[default]
    Crisp,
    /// 均衡 1080p 高清（max_width = 1920）
    Balanced,
    /// 低带宽 720p 流畅（max_width = 1280）
    Smooth,
}

impl QualityPreset {
    pub fn max_width(self) -> u16 {
        match self {
            Self::Crisp => 0,
            Self::Balanced => 1920,
            Self::Smooth => 1280,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Crisp => "超清原画",
            Self::Balanced => "均衡高清",
            Self::Smooth => "流畅省流",
        }
    }
}

/// 远控视口缩放模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewportScaleMode {
    /// 自适应窗口（保持纵横比，GPU 硬件缩放）
    #[default]
    Adaptive,
    /// 1:1 原始物理像素
    Original,
}

/// 跨平台键位映射模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionKeymapMode {
    #[default]
    Smart,
    Raw,
}

/// 顶部悬浮工具栏当前展开的二级菜单（互斥，同时最多展开一个）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarPopover {
    Stats,
    Display,
    Actions,
}

/// 链路类型摘要。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkPathKind {
    #[default]
    Connecting,
    DirectP2p,
    Relay,
}

/// 远控会话实时遥测快照（由 `session/` 后台 Actor 推送给 `state/`）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionTelemetry {
    pub path: LinkPathKind,
    pub rtt_ms: u32,
    pub capture_width: u16,
    pub capture_height: u16,
    pub encode_width: u16,
    pub encode_height: u16,
    pub decoded_fps: u8,
    pub decode_us: u32,
    pub dropped_frames: u64,
    pub bitrate_kbps: u32,
    pub bt709_full: bool,
    pub monitor_index: usize,
    pub monitor_count: usize,
    pub encoder_backend: String,
    pub decoder_backend: String,
    pub partial_uploads: u64,
    pub full_uploads: u64,
    pub skipped_static_frames: u64,
    pub host_video_caps: u32,
}

/// 远端独立硬件光标状态（`u16` 定点归一化坐标 `0..=65535`，保留 `Eq` 且 4K 下亚像素精度 < 0.06px）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteCursorState {
    pub x_norm_u16: u16,
    pub y_norm_u16: u16,
    pub visible: bool,
    pub shape: CursorShapeKind,
}

impl RemoteCursorState {
    pub fn from_norm(x_norm: f32, y_norm: f32, visible: bool, shape: CursorShapeKind) -> Self {
        let q = |v: f32| -> u16 {
            if v.is_finite() {
                (v.clamp(0.0, 1.0) * u16::MAX as f32).round() as u16
            } else {
                0
            }
        };
        Self {
            x_norm_u16: q(x_norm),
            y_norm_u16: q(y_norm),
            visible,
            shape,
        }
    }

    pub fn x_norm(self) -> f32 {
        self.x_norm_u16 as f32 / u16::MAX as f32
    }

    pub fn y_norm(self) -> f32 {
        self.y_norm_u16 as f32 / u16::MAX as f32
    }
}

/// 会话内文字聊天条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatEntry {
    pub from_remote: bool,
    pub text: String,
}

/// 单个远控桌面标签页的完整无头状态。
#[derive(Debug, Clone)]
pub struct RemoteSessionState {
    pub id: SessionId,
    pub peer_id: String,
    pub display_name: String,
    pub view_only: bool,
    pub muted: bool,
    pub clipboard_sync: bool,
    pub quality: QualityPreset,
    pub chroma_mode: ChromaMode,
    pub scale_mode: ViewportScaleMode,
    pub zoom_pct: u16,
    pub match_host_display: bool,
    pub virtual_display_4k: bool,
    pub keymap_mode: SessionKeymapMode,
    pub fullscreen: bool,
    pub toolbar_pinned: bool,
    pub toolbar_expanded: bool,
    pub open_popover: Option<ToolbarPopover>,
    pub hud_visible: bool,
    pub host_locked: bool,
    pub background_paused: bool,
    pub status_banner: String,
    pub telemetry: SessionTelemetry,
    pub remote_cursor: Option<RemoteCursorState>,
    pub chat_open: bool,
    pub chat_unread: usize,
    pub chat_messages: Vec<ChatEntry>,
}

impl RemoteSessionState {
    pub fn new(id: SessionId, peer_id: String, display_name: String, view_only: bool) -> Self {
        Self {
            id,
            peer_id,
            display_name,
            view_only,
            muted: false,
            clipboard_sync: true,
            quality: QualityPreset::Crisp,
            chroma_mode: ChromaMode::AutoSmart,
            scale_mode: ViewportScaleMode::Adaptive,
            zoom_pct: 100,
            match_host_display: false,
            virtual_display_4k: false,
            keymap_mode: SessionKeymapMode::Smart,
            fullscreen: false,
            toolbar_pinned: true,
            toolbar_expanded: true,
            open_popover: None,
            hud_visible: false,
            host_locked: false,
            background_paused: false,
            status_banner: "正在建立 QUIC 连接...".to_string(),
            telemetry: SessionTelemetry {
                monitor_count: 1,
                bt709_full: true,
                ..SessionTelemetry::default()
            },
            remote_cursor: None,
            chat_open: false,
            chat_unread: 0,
            chat_messages: Vec::new(),
        }
    }

    /// 唯一权威的输入转发门控：仅观看、被控锁屏或处于后台暂停态时严禁下发键鼠。
    pub fn can_forward_input(&self) -> bool {
        !self.view_only && !self.host_locked && !self.background_paused
    }

    /// 切换悬浮栏二级弹窗（再次点击同一项则收起）。
    pub fn toggle_popover(&mut self, menu: ToolbarPopover) {
        if self.open_popover == Some(menu) {
            self.open_popover = None;
        } else {
            self.toolbar_expanded = true;
            self.open_popover = Some(menu);
        }
    }

    /// 鼠标移出未固定悬浮栏时自动收起（存在打开的二级弹窗时不误收起）。
    pub fn on_toolbar_pointer_leave(&mut self) {
        if !self.toolbar_pinned && self.open_popover.is_none() {
            self.toolbar_expanded = false;
        }
    }

    /// 鼠标移入顶部热区时自动展开。
    pub fn on_toolbar_pointer_enter(&mut self) {
        if !self.toolbar_pinned {
            self.toolbar_expanded = true;
        }
    }

    /// 收到远端聊天消息。
    pub fn push_chat(&mut self, from_remote: bool, text: String) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        self.chat_messages.push(ChatEntry {
            from_remote,
            text: trimmed.to_string(),
        });
        if self.chat_messages.len() > 200 {
            let drain = self.chat_messages.len() - 200;
            self.chat_messages.drain(0..drain);
        }
        if from_remote && !self.chat_open {
            self.chat_unread = self.chat_unread.saturating_add(1);
        }
    }
}

/// 远端共享目录中的单个文件展示条目（无头纯数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFileRow {
    pub name: String,
    pub size: u64,
}

/// 当前正在进行中的上传/下载进度快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTransferProgress {
    pub label: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
}

/// 单个文件传输标签页的无头状态。
#[derive(Debug, Clone)]
pub struct FileSessionState {
    pub id: SessionId,
    pub peer_id: String,
    pub display_name: String,
    pub path: LinkPathKind,
    pub remote_dir: String,
    pub remote_files: Vec<RemoteFileRow>,
    pub filter_keyword: String,
    pub local_download_dir: String,
    pub upload_path_input: String,
    pub pending_uploads: VecDeque<PathBuf>,
    pub busy: bool,
    pub progress: Option<FileTransferProgress>,
    pub status_message: String,
    pub last_error: Option<String>,
}

impl FileSessionState {
    pub fn new(id: SessionId, peer_id: String, display_name: String) -> Self {
        Self {
            id,
            peer_id,
            display_name,
            path: LinkPathKind::Connecting,
            remote_dir: String::new(),
            remote_files: Vec::new(),
            filter_keyword: String::new(),
            local_download_dir: String::new(),
            upload_path_input: String::new(),
            pending_uploads: VecDeque::new(),
            busy: false,
            progress: None,
            status_message: "正在连接远端共享目录...".to_string(),
            last_error: None,
        }
    }
}
