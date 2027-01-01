//! 本机正在被控时的悬浮状态胶囊与双向聊天回复面板（纯 egui 展示层）。

use eframe::egui::{self, Align2, Color32, CornerRadius, Margin, RichText, Stroke};

use crate::state::session::ChatEntry;

use super::palette::{UiTheme, short_peer_label};

/// 本机被控悬浮面板回传给应用壳层的指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostSessionCommand {
    SendChat(String),
    Disconnect,
}

/// 本机被控活跃会话的纯 UI 展示视图。
pub struct HostSessionPanelView<'a> {
    pub peer_id: &'a str,
    pub peer_label: &'a str,
    pub chat_open: &'a mut bool,
    pub unread: &'a mut usize,
    pub messages: &'a [ChatEntry],
    pub draft: &'a mut String,
}

/// 在桌面右下/左下悬浮渲染“正在被控中”指示条与可展开双向聊天回复抽屉。
pub fn render_host_session_panel(
    ctx: &egui::Context,
    view: &mut HostSessionPanelView<'_>,
    theme: UiTheme,
    cmds: &mut Vec<HostSessionCommand>,
) {
    egui::Area::new(egui::Id::new("meshdesk_host_incoming_panel"))
        .anchor(Align2::LEFT_BOTTOM, egui::vec2(16.0, -16.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme.bg_panel)
                .stroke(Stroke::new(1.0_f32, theme.ok.gamma_multiply(0.75)))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_min_width(280.0);
                    ui.set_max_width(340.0);

                    ui.horizontal(|ui| {
                        ui.label(RichText::new("●").size(10.0).color(theme.ok));
                        let title = if view.peer_label.is_empty() {
                            short_peer_label(view.peer_id)
                        } else {
                            view.peer_label.to_string()
                        };
                        ui.label(
                            RichText::new(format!("正在被控 · {title}"))
                                .strong()
                                .size(12.5)
                                .color(theme.text_primary),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("断开").size(11.5).color(Color32::WHITE),
                                    )
                                    .fill(theme.danger),
                                )
                                .on_hover_text("立即断开当前远端控制会话")
                                .clicked()
                            {
                                cmds.push(HostSessionCommand::Disconnect);
                            }
                            let chat_label = if *view.unread > 0 {
                                format!("聊天({})", *view.unread)
                            } else if *view.chat_open {
                                "收起".to_string()
                            } else {
                                "聊天".to_string()
                            };
                            if ui.selectable_label(*view.chat_open, chat_label).clicked() {
                                *view.chat_open = !*view.chat_open;
                                if *view.chat_open {
                                    *view.unread = 0;
                                }
                            }
                        });
                    });

                    if *view.chat_open {
                        ui.add_space(6.0);
                        ui.separator();
                        egui::ScrollArea::vertical()
                            .max_height(160.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                if view.messages.is_empty() {
                                    ui.label(
                                        RichText::new("暂无聊天消息，可在此与主控端沟通。")
                                            .size(11.5)
                                            .color(theme.text_muted),
                                    );
                                } else {
                                    for msg in view.messages {
                                        let (who, color) = if msg.from_remote {
                                            ("主控", theme.ok)
                                        } else {
                                            ("本机", theme.accent)
                                        };
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(RichText::new(format!("{who}:")).size(11.5).strong().color(color));
                                            ui.label(RichText::new(&msg.text).size(12.0).color(theme.text_primary));
                                        });
                                    }
                                }
                            });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let resp = ui.add(
                                egui::TextEdit::singleline(view.draft)
                                    .desired_width(220.0)
                                    .hint_text("回复主控端..."),
                            );
                            let enter = resp.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if (ui.button("发送").clicked() || enter)
                                && !view.draft.trim().is_empty()
                            {
                                let text = view.draft.trim().to_string();
                                view.draft.clear();
                                cmds.push(HostSessionCommand::SendChat(text));
                            }
                        });
                    }
                });
        });
}
