//! 远控会话内部交互动作的状态转移实现（从 `state/mod.rs` 拆分以严格遵守 ≤400 行上限）。

use super::actions::{StateEffect, UiAction};
use super::session::SessionKeymapMode;
use super::tabs::TabId;
use super::WorkspaceState;

impl WorkspaceState {
    pub(super) fn apply_session_action(
        &mut self,
        action: UiAction,
        effects: &mut Vec<StateEffect>,
    ) {
        match action {
            UiAction::ToggleSessionViewOnly(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.view_only = !s.view_only;
                    if s.view_only {
                        effects.push(StateEffect::ReleaseSessionInputs(id));
                    }
                }
            }
            UiAction::ToggleSessionMute(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.muted = !s.muted;
                    effects.push(StateEffect::ApplySessionMute {
                        session_id: id,
                        muted: s.muted,
                    });
                }
            }
            UiAction::ToggleSessionClipboard(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.clipboard_sync = !s.clipboard_sync;
                    effects.push(StateEffect::ApplySessionClipboard {
                        session_id: id,
                        enabled: s.clipboard_sync,
                    });
                }
            }
            UiAction::SetSessionQuality(id, q) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.quality = q;
                    effects.push(StateEffect::ApplySessionQuality {
                        session_id: id,
                        max_width: q.max_width(),
                    });
                }
            }
            UiAction::SetSessionChromaMode(id, mode) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.chroma_mode = mode;
                    effects.push(StateEffect::SetChromaMode {
                        session_id: id,
                        mode,
                    });
                }
            }
            UiAction::SetSessionScaleMode(id, m) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.scale_mode = m;
                    if m == super::session::ViewportScaleMode::Original {
                        s.zoom_pct = 100;
                    }
                }
            }
            UiAction::SetSessionZoomPct(id, pct) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.scale_mode = super::session::ViewportScaleMode::Adaptive;
                    s.zoom_pct = pct.clamp(50, 200);
                }
            }
            UiAction::ResetSessionViewport(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.scale_mode = super::session::ViewportScaleMode::Adaptive;
                    s.zoom_pct = 100;
                }
            }
            UiAction::ToggleSessionFavorite(id) => {
                if let Some(s) = self.remotes.get(&id) {
                    effects.push(StateEffect::ToggleDeviceFavorite {
                        peer_id: s.peer_id.clone(),
                        display_name: s.display_name.clone(),
                    });
                }
            }
            UiAction::ToggleSessionMatchHostDisplay(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.match_host_display = !s.match_host_display;
                }
            }
            UiAction::ToggleSessionVirtualDisplay4k(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.virtual_display_4k = !s.virtual_display_4k;
                    effects.push(StateEffect::SetVirtualDisplay {
                        session_id: id,
                        enabled: s.virtual_display_4k,
                        width: 3840,
                        height: 2160,
                        refresh_hz: 60,
                        exclusive: true,
                    });
                }
            }
            UiAction::RestoreSessionHostDisplay(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.match_host_display = false;
                    s.virtual_display_4k = false;
                    effects.push(StateEffect::RestoreHostDisplay(id));
                }
            }
            UiAction::ToggleSessionKeymap(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.keymap_mode = match s.keymap_mode {
                        SessionKeymapMode::Smart => SessionKeymapMode::Raw,
                        SessionKeymapMode::Raw => SessionKeymapMode::Smart,
                    };
                }
            }
            UiAction::ToggleSessionFullscreen(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.fullscreen = !s.fullscreen;
                }
            }
            UiAction::ExitFullscreenIfActive => {
                if let Some(id) = self.tabs.active_remote_session()
                    && let Some(s) = self.remotes.get_mut(&id)
                {
                    s.fullscreen = false;
                }
            }
            UiAction::ToggleToolbarPin(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.toolbar_pinned = !s.toolbar_pinned;
                    if s.toolbar_pinned {
                        s.toolbar_expanded = true;
                    }
                }
            }
            UiAction::SetToolbarExpanded(id, expanded) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.toolbar_expanded = expanded;
                    if !expanded {
                        s.open_popover = None;
                    }
                }
            }
            UiAction::ToolbarPointerLeave(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.on_toolbar_pointer_leave();
                }
            }
            UiAction::ToolbarPointerEnter(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.on_toolbar_pointer_enter();
                }
            }
            UiAction::ToggleToolbarPopover(id, pop) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.toggle_popover(pop);
                }
            }
            UiAction::CloseToolbarPopover(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.open_popover = None;
                }
            }
            UiAction::ToggleSessionHud(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.hud_visible = !s.hud_visible;
                }
            }
            UiAction::ReconnectSession(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.host_locked = false;
                    s.open_popover = None;
                    s.status_banner = "正在重新建立 QUIC 连接...".to_string();
                    let peer_id = s.peer_id.clone();
                    let view_only = s.view_only;
                    self.tabs.set_tab_path(TabId::Remote(id), super::session::LinkPathKind::Connecting);
                    effects.push(StateEffect::CloseSession(id));
                    effects.push(StateEffect::StartRemoteSession {
                        session_id: id,
                        peer_id,
                        view_only,
                    });
                }
            }
            UiAction::SwitchSessionMonitor(id, idx) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.telemetry.monitor_index = idx;
                    effects.push(StateEffect::SwitchRemoteMonitor {
                        session_id: id,
                        monitor_index: idx,
                    });
                }
            }
            UiAction::RequestSessionKeyframe(id) => {
                if self.remotes.contains_key(&id) {
                    effects.push(StateEffect::SendKeyframeRequest(id));
                }
            }
            UiAction::WakeSessionHost(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.host_locked = false;
                    s.status_banner = "已发送唤醒指令...".to_string();
                    effects.push(StateEffect::SendWakeHost(id));
                }
            }
            UiAction::SendSessionSas(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.status_banner = "已发送 Ctrl+Alt+Del (SAS) 安全注意序列...".to_string();
                    effects.push(StateEffect::SendSas(id));
                }
            }
            UiAction::SetSessionHostLocked(id, locked, msg) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.host_locked = locked;
                    s.status_banner = msg;
                    if locked {
                        effects.push(StateEffect::ReleaseSessionInputs(id));
                    }
                }
            }
            UiAction::UpdateSessionTelemetry(id, tel) => {
                self.tabs.set_tab_path(TabId::Remote(id), tel.path);
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.telemetry = tel;
                }
            }
            UiAction::UpdateSessionCursor(id, cursor) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.remote_cursor = Some(cursor);
                }
            }
            UiAction::ToggleSessionChat(id) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.chat_open = !s.chat_open;
                    if s.chat_open {
                        s.chat_unread = 0;
                    }
                }
            }
            UiAction::SendSessionChat(id, text) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    let trimmed = text.trim().to_string();
                    if !trimmed.is_empty() {
                        s.push_chat(false, trimmed.clone());
                        effects.push(StateEffect::SendChatText {
                            session_id: id,
                            text: trimmed,
                        });
                    }
                }
            }
            UiAction::ReceiveSessionChat(id, text) => {
                if let Some(s) = self.remotes.get_mut(&id) {
                    s.push_chat(true, text);
                }
            }
            _ => {}
        }
    }
}
