//! `MeshDeskShell` 的本机被控入站审批与活跃被控会话（双向聊天/一键断开）绑定模块。

use eframe::egui;
use meshdesk_transport::identity::short_node_code;

use crate::host_service::{HostApprovalDecision, HostUiEvent};
use crate::state::actions::UiAction;
use crate::state::home::IncomingApprovalPrompt;
use crate::state::session::ChatEntry;
use crate::ui::host_session_panel::{
    HostSessionCommand, HostSessionPanelView, render_host_session_panel,
};
use crate::ui::palette::UiTheme;

use super::shell::MeshDeskShell;

/// 本机正在被控时的轻量 UI 状态。
pub(super) struct IncomingHostSessionUi {
    pub peer_id: String,
    pub peer_label: String,
    pub chat_open: bool,
    pub unread: usize,
    pub messages: Vec<ChatEntry>,
    pub draft: String,
}

impl IncomingHostSessionUi {
    fn new(peer_id: String, peer_label: String) -> Self {
        Self {
            peer_id,
            peer_label,
            chat_open: false,
            unread: 0,
            messages: Vec::new(),
            draft: String::new(),
        }
    }
}

impl MeshDeskShell {
    fn resolve_peer_display_label(&self, peer_id: &str) -> String {
        self.console
            .devices()
            .iter()
            .find(|d| d.peer_id == peer_id)
            .map(|d| d.name.clone())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| short_node_code(peer_id))
    }

    pub(super) fn drain_host_events(&mut self) {
        let Some(bridge) = self.host_bridge.clone() else {
            return;
        };
        for ev in bridge.drain_events() {
            match ev {
                HostUiEvent::IncomingRequest {
                    request_id,
                    peer_id,
                    default_allow_input,
                    default_allow_audio,
                    default_allow_file_transfer,
                    default_allow_clipboard,
                } => {
                    let caller_label = self.resolve_peer_display_label(&peer_id);
                    let _ = self.workspace.apply(UiAction::ShowIncomingPrompt(
                        IncomingApprovalPrompt {
                            request_id,
                            caller_peer_id: peer_id,
                            caller_label,
                            allow_input: default_allow_input,
                            allow_audio: default_allow_audio,
                            allow_file_transfer: default_allow_file_transfer,
                            allow_clipboard: default_allow_clipboard,
                        },
                    ));
                }
                HostUiEvent::SessionStarted { peer_id } => {
                    let label = self.resolve_peer_display_label(&peer_id);
                    self.incoming_session = Some(IncomingHostSessionUi::new(peer_id, label.clone()));
                    let _ = self.workspace.apply(UiAction::SetNotice {
                        message: format!("远端设备 {label} 已接入本机"),
                        is_error: false,
                    });
                }
                HostUiEvent::SessionEnded { peer_id } => {
                    if self
                        .incoming_session
                        .as_ref()
                        .is_some_and(|s| s.peer_id == peer_id)
                    {
                        self.incoming_session = None;
                    }
                    let _ = self.workspace.apply(UiAction::SetNotice {
                        message: "远端接入会话已结束".to_string(),
                        is_error: false,
                    });
                }
                HostUiEvent::ChatReceived { peer_id, text } => {
                    let label = self.resolve_peer_display_label(&peer_id);
                    let sess = self
                        .incoming_session
                        .get_or_insert_with(|| IncomingHostSessionUi::new(peer_id, label.clone()));
                    sess.messages.push(ChatEntry {
                        from_remote: true,
                        text: text.clone(),
                    });
                    if !sess.chat_open {
                        sess.unread = sess.unread.saturating_add(1);
                        let _ = self.workspace.apply(UiAction::SetNotice {
                            message: format!("主控端消息（{label}）：{text}"),
                            is_error: false,
                        });
                    }
                }
            }
        }
    }

    pub(super) fn resolve_incoming_approval(
        &mut self,
        request_id: u64,
        accepted: bool,
        allow_input: bool,
        allow_audio: bool,
        allow_file_transfer: bool,
        allow_clipboard: bool,
    ) {
        if let Some(bridge) = &self.host_bridge {
            let delivered = bridge.resolve_approval(
                request_id,
                HostApprovalDecision {
                    accepted,
                    allow_input,
                    allow_audio,
                    allow_file_transfer,
                    allow_clipboard,
                },
            );
            let msg = if !delivered {
                "该呼入请求已超时或被远端取消"
            } else if accepted {
                "已允许远端接入本机"
            } else {
                "已拒绝该远端连接请求"
            };
            let _ = self.workspace.apply(UiAction::SetNotice {
                message: msg.to_string(),
                is_error: !delivered,
            });
        }
    }

    pub(super) fn render_host_session_overlay(&mut self, ctx: &egui::Context, theme: UiTheme) {
        let mut cmds = Vec::new();
        if let Some(sess) = self.incoming_session.as_mut() {
            let mut view = HostSessionPanelView {
                peer_id: &sess.peer_id,
                peer_label: &sess.peer_label,
                chat_open: &mut sess.chat_open,
                unread: &mut sess.unread,
                messages: &sess.messages,
                draft: &mut sess.draft,
            };
            render_host_session_panel(ctx, &mut view, theme, &mut cmds);
        }
        for cmd in cmds {
            match cmd {
                HostSessionCommand::SendChat(text) => {
                    if let Some(bridge) = &self.host_bridge
                        && bridge.send_host_chat(text.clone())
                        && let Some(sess) = self.incoming_session.as_mut()
                    {
                        sess.messages.push(ChatEntry {
                            from_remote: false,
                            text,
                        });
                    }
                }
                HostSessionCommand::Disconnect => {
                    if let Some(bridge) = &self.host_bridge {
                        let _ = bridge.disconnect_active_session();
                    }
                }
            }
        }
    }
}
