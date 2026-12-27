//! 远端呼入连接审批弹窗（参照 RustDesk 交互式逐项授权确认弹窗）。

use eframe::egui::{self, Align2, Color32};

use crate::state::actions::UiAction;
use crate::state::home::IncomingApprovalPrompt;

use super::palette::{UiTheme, short_peer_label};

pub fn render_incoming_approval_modal(
    ctx: &egui::Context,
    prompt: &mut IncomingApprovalPrompt,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
) {
    egui::Window::new("收到远端连接请求")
        .anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.set_min_width(320.0);
            ui.label(
                egui::RichText::new(format!("来访设备：{}", prompt.caller_label))
                    .strong()
                    .size(14.0),
            );
            ui.label(
                egui::RichText::new(format!("节点 ID：{}", short_peer_label(&prompt.caller_peer_id)))
                    .monospace()
                    .size(11.5)
                    .color(theme.text_muted),
            );
            ui.add_space(8.0);
            ui.label(egui::RichText::new("本次会话授权范围：").size(12.0));
            ui.checkbox(&mut prompt.allow_input, "允许键鼠操控");
            ui.checkbox(&mut prompt.allow_audio, "允许系统音频回传");
            ui.checkbox(&mut prompt.allow_file_transfer, "允许文件传输");
            ui.checkbox(&mut prompt.allow_clipboard, "允许剪贴板同步");
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("接受连接").color(Color32::WHITE))
                            .fill(theme.ok),
                    )
                    .clicked()
                {
                    actions.push(UiAction::AcceptIncomingPrompt);
                }
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new("拒绝").color(Color32::WHITE))
                            .fill(theme.danger),
                    )
                    .clicked()
                {
                    actions.push(UiAction::RejectIncomingPrompt);
                }
            });
        });
}
