//! 状态机动作 (`UiAction`) 与副作用指令 (`StateEffect`) 定义。

use meshdesk_proto::ChromaMode;

use super::home::{HomeSubTab, HomeViewMode, IncomingApprovalPrompt, SettingsSection};
use super::session::{
    QualityPreset, RemoteCursorState, SessionId, SessionTelemetry, ToolbarPopover,
    ViewportScaleMode,
};
use super::tabs::TabId;

/// 由 `ui/` 或后台回调派发给状态机的所有动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    // 标签页导航
    OpenRemote {
        peer_id: String,
        display_name: String,
        view_only: bool,
    },
    OpenFiles {
        peer_id: String,
        display_name: String,
    },
    OpenSettings(SettingsSection),
    ActivateTab(TabId),
    CloseTab(TabId),

    // 主页与壳层交互
    ToggleTheme,
    SetHomeSubTab(HomeSubTab),
    SetHomeViewMode(HomeViewMode),
    SetHomeSearch(String),
    SetHomeGroupFilter(String),
    SetSettingsSection(SettingsSection),
    ToggleRevealToken,
    SetNotice {
        message: String,
        is_error: bool,
    },
    DismissNotice,

    // 呼入审批弹窗
    ShowIncomingPrompt(IncomingApprovalPrompt),
    AcceptIncomingPrompt,
    RejectIncomingPrompt,

    // 远控会话控制
    ToggleSessionViewOnly(SessionId),
    ToggleSessionMute(SessionId),
    ToggleSessionClipboard(SessionId),
    SetSessionQuality(SessionId, QualityPreset),
    SetSessionChromaMode(SessionId, ChromaMode),
    SetSessionScaleMode(SessionId, ViewportScaleMode),
    SetSessionZoomPct(SessionId, u16),
    ResetSessionViewport(SessionId),
    ToggleSessionFavorite(SessionId),
    ToggleSessionMatchHostDisplay(SessionId),
    ToggleSessionVirtualDisplay4k(SessionId),
    RestoreSessionHostDisplay(SessionId),
    ToggleSessionKeymap(SessionId),
    ToggleSessionFullscreen(SessionId),
    ExitFullscreenIfActive,
    ToggleToolbarPin(SessionId),
    SetToolbarExpanded(SessionId, bool),
    ToolbarPointerLeave(SessionId),
    ToolbarPointerEnter(SessionId),
    ToggleToolbarPopover(SessionId, ToolbarPopover),
    CloseToolbarPopover(SessionId),
    ToggleSessionHud(SessionId),
    ReconnectSession(SessionId),
    SwitchSessionMonitor(SessionId, usize),
    RequestSessionKeyframe(SessionId),
    WakeSessionHost(SessionId),
    SendSessionSas(SessionId),
    SetSessionHostLocked(SessionId, bool, String),
    UpdateSessionTelemetry(SessionId, SessionTelemetry),
    UpdateSessionCursor(SessionId, RemoteCursorState),
    ToggleSessionChat(SessionId),
    SendSessionChat(SessionId, String),
    ReceiveSessionChat(SessionId, String),
}

/// 状态机输出给 `session/` / `render/` / 外部副作用层的显式指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateEffect {
    StartRemoteSession {
        session_id: SessionId,
        peer_id: String,
        view_only: bool,
    },
    StartFileSession {
        session_id: SessionId,
        peer_id: String,
    },
    /// 1A 策略：远控标签切到后台时暂停解码并归还帧缓冲到全局池。
    PauseSessionVideo(SessionId),
    /// 1A 策略：远控标签切回前台时恢复解码并向被控端请求 IDR 关键帧。
    ResumeSessionVideo(SessionId),
    /// 关闭标签时确定性销毁会话 Actor 并释放所有缓冲。
    CloseSession(SessionId),
    /// 仅观看/锁屏/失焦时下发全键释放防止卡键。
    ReleaseSessionInputs(SessionId),
    ApplySessionQuality {
        session_id: SessionId,
        max_width: u16,
    },
    ApplySessionMute {
        session_id: SessionId,
        muted: bool,
    },
    ApplySessionClipboard {
        session_id: SessionId,
        enabled: bool,
    },
    SwitchRemoteMonitor {
        session_id: SessionId,
        monitor_index: usize,
    },
    RestoreHostDisplay(SessionId),
    SetVirtualDisplay {
        session_id: SessionId,
        enabled: bool,
        width: u16,
        height: u16,
        refresh_hz: u16,
        exclusive: bool,
    },
    SetChromaMode {
        session_id: SessionId,
        mode: ChromaMode,
    },
    SendKeyframeRequest(SessionId),
    SendWakeHost(SessionId),
    SendSas(SessionId),
    SendChatText {
        session_id: SessionId,
        text: String,
    },
    ToggleDeviceFavorite {
        peer_id: String,
        display_name: String,
    },
    ResolveIncomingApproval {
        request_id: u64,
        accepted: bool,
        allow_input: bool,
        allow_audio: bool,
        allow_file_transfer: bool,
        allow_clipboard: bool,
    },
}
