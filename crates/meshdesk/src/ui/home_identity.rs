//! 主页左侧身份栏（参照 RustDesk "你的桌面" 非对称左栏，明示私有中继状态与被控权限）。

use eframe::egui;

use crate::state::actions::UiAction;
use crate::state::home::SettingsSection;

use super::palette::{UiTheme, short_peer_label, status_pill};

/// 左侧身份栏渲染所需的只读视图快照。
pub struct HomeIdentityView<'a> {
    pub local_peer_id: &'a str,
    pub local_ticket: &'a str,
    pub host_enabled: bool,
    pub host_unattended_access: bool,
    pub access_token: &'a str,
    pub reveal_token: bool,
    pub allowlist_count: usize,
    pub relay_url: Option<&'a str>,
    pub allow_input: bool,
    pub allow_audio: bool,
    pub allow_file_transfer: bool,
    pub allow_clipboard: bool,
}

pub fn render_home_identity(
    ui: &mut egui::Ui,
    view: &HomeIdentityView<'_>,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 10.0;

        // 顶部品牌标识
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("MeshDesk")
                    .size(18.0)
                    .strong()
                    .color(theme.text_primary),
            );
            status_pill(
                ui,
                "4K 原生 · BT.709",
                theme.accent.gamma_multiply(0.25),
                theme.text_primary,
            );
        });
        ui.label(
            egui::RichText::new("QUIC P2P 端到端加密远控")
                .size(11.5)
                .color(theme.text_muted),
        );

        // 节点 ID 卡片
        theme.card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("你的节点 ID").size(12.0).color(theme.text_muted));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (txt, col) = if view.host_enabled {
                        ("允许被控", theme.ok)
                    } else {
                        ("仅主控", theme.text_muted)
                    };
                    status_pill(ui, txt, col.gamma_multiply(0.2), col);
                });
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(short_peer_label(view.local_peer_id))
                    .monospace()
                    .size(15.0)
                    .strong()
                    .color(theme.text_primary),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("复制 ID").clicked() {
                    ui.ctx().copy_text(view.local_peer_id.to_string());
                    actions.push(UiAction::SetNotice {
                        message: "已复制本机节点 ID".to_string(),
                        is_error: false,
                    });
                }
                if ui.button("复制凭证").clicked() {
                    ui.ctx().copy_text(view.local_ticket.to_string());
                    actions.push(UiAction::SetNotice {
                        message: "已复制完整连接凭证".to_string(),
                        is_error: false,
                    });
                }
            });
        });

        // 访问口令与白名单卡片
        theme.card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("访问口令").size(12.0).color(theme.text_muted));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("安全策略").clicked() {
                        actions.push(UiAction::OpenSettings(SettingsSection::Security));
                    }
                });
            });
            ui.add_space(4.0);
            let masked = if view.access_token.is_empty() {
                "未设置（建议配置口令）".to_string()
            } else if view.reveal_token {
                view.access_token.to_string()
            } else {
                "••••••••••••".to_string()
            };
            ui.add(
                egui::Label::new(egui::RichText::new(masked).monospace().size(12.5))
                    .wrap_mode(egui::TextWrapMode::Truncate),
            );
            if !view.access_token.is_empty() {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .small_button(if view.reveal_token { "隐藏" } else { "显示" })
                        .clicked()
                    {
                        actions.push(UiAction::ToggleRevealToken);
                    }
                    if ui.small_button("复制").clicked() {
                        ui.ctx().copy_text(view.access_token.to_string());
                        actions.push(UiAction::SetNotice {
                            message: "已复制本机访问口令".to_string(),
                            is_error: false,
                        });
                    }
                });
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let unattended_ready = view.host_unattended_access
                    && (!view.access_token.is_empty() || view.allowlist_count > 0);
                let (u_txt, u_col) = if !view.host_unattended_access {
                    ("仅人工审批", theme.text_muted)
                } else if unattended_ready {
                    ("无人值守就绪", theme.ok)
                } else {
                    ("无人值守待设口令/白名单", theme.warn)
                };
                status_pill(ui, u_txt, u_col.gamma_multiply(0.18), u_col);
                ui.label(
                    egui::RichText::new(format!("白名单 {} 台", view.allowlist_count))
                        .size(11.0)
                        .color(theme.text_muted),
                );
            });
        });

        // 显式私有/公共中继卡片（解决 RustDesk 中继藏得深的问题）
        theme.card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (label, col) = if view.relay_url.is_some() {
                    ("私有中继已配置", theme.ok)
                } else {
                    ("默认公共中继", theme.warn)
                };
                status_pill(ui, label, col.gamma_multiply(0.2), col);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("配置").clicked() {
                        actions.push(UiAction::OpenSettings(SettingsSection::Network));
                    }
                });
            });
            if let Some(url) = view.relay_url {
                ui.add_space(3.0);
                ui.label(
                    egui::RichText::new(url)
                        .monospace()
                        .size(11.0)
                        .color(theme.text_muted),
                );
            }
        });

        // 底部被控权限摘要胶囊
        ui.horizontal_wrapped(|ui| {
            for (name, on) in [
                ("键鼠", view.allow_input),
                ("音频", view.allow_audio),
                ("文件", view.allow_file_transfer),
                ("剪贴板", view.allow_clipboard),
            ] {
                let col = if on { theme.ok } else { theme.text_muted };
                status_pill(
                    ui,
                    &format!("{} {}", if on { "✓" } else { "×" }, name),
                    col.gamma_multiply(0.16),
                    col,
                );
            }
        });
    });
}
