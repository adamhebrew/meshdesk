//! 独立「设置」标签页（左侧分组导航：常规 / 安全 / 网络 / 显示 / 存储；右侧常驻底部保存栏）。

use eframe::egui;

use crate::console_state::ConfigDraft;
use crate::state::actions::UiAction;
use crate::state::home::SettingsSection;

use super::palette::{UiTheme, status_pill};
use super::settings_sections::{
    render_display_section, render_general_section, render_network_section,
    render_security_section, render_storage_section,
};

/// 私有中继探测状态只读视图（零网络层依赖）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayProbeUiKind {
    Idle,
    Probing,
    Ok(u64),
    Err,
}

/// 私有中继探测视图快照。
pub struct RelayProbeView<'a> {
    pub kind: RelayProbeUiKind,
    pub tested_url: &'a str,
    pub detail: &'a str,
}

/// 开机自启只读视图快照。
pub struct AutostartView<'a> {
    pub supported: bool,
    pub installed: bool,
    pub running: bool,
    pub busy: bool,
    pub state: &'a str,
    pub detail: &'a str,
}

/// 设置页所需的外部上下文与临时输入缓冲。
pub struct SettingsViewContext<'a> {
    pub allow_peers: &'a [String],
    pub allow_peer_input: &'a mut String,
    pub ca_pem_input: &'a mut String,
    pub relay_probe: RelayProbeView<'a>,
    pub autostart: AutostartView<'a>,
    pub active_relay_url: Option<&'a str>,
    pub active_relay_ca_cert: Option<&'a str>,
}

/// 设置页向宿主壳层发出的持久化/维护指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsCommand {
    Save,
    Discard,
    ManualCleanup,
    TestRelay {
        url: String,
        ca_cert: Option<String>,
    },
    ImportRelayCaPem(String),
    AddAllowPeers(String),
    RemoveAllowPeer(usize),
    InstallAutostart,
    UninstallAutostart,
}

/// 布局自检返回值（供无头几何回归测试断言按钮不越界、可见性正确）。
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct SettingsLayoutMetrics {
    pub save_button_rect: Option<egui::Rect>,
    pub test_relay_button_rect: Option<egui::Rect>,
    pub footer_rect: Option<egui::Rect>,
}

#[allow(clippy::too_many_arguments)]
pub fn render_settings_view(
    ui: &mut egui::Ui,
    section: SettingsSection,
    draft: &mut ConfigDraft,
    dirty: bool,
    ctx: &mut SettingsViewContext<'_>,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
    commands: &mut Vec<SettingsCommand>,
) -> SettingsLayoutMetrics {
    let mut metrics = SettingsLayoutMetrics::default();

    ui.horizontal_top(|ui| {
        // 左侧分组菜单
        ui.vertical(|ui| {
            ui.set_width(148.0);
            ui.spacing_mut().item_spacing.y = 6.0;
            for (sec, label) in [
                (SettingsSection::General, "常规"),
                (SettingsSection::Security, "安全与授权"),
                (SettingsSection::Network, "网络与中继"),
                (SettingsSection::Display, "显示与画质"),
                (SettingsSection::Storage, "存储与维护"),
            ] {
                if ui.selectable_label(section == sec, label).clicked() {
                    actions.push(UiAction::SetSettingsSection(sec));
                }
            }
        });

        ui.separator();

        // 右侧：上方可滚动配置区 + 底部常驻保存操作栏（1A）
        ui.vertical(|ui| {
            let right_w = ui.available_width();
            ui.set_width(right_w);
            let footer_reserve = 58.0;
            let scroll_h = (ui.available_height() - footer_reserve).max(160.0);

            egui::ScrollArea::vertical()
                .id_salt("settings_detail_scroll")
                .max_height(scroll_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    theme.card_frame().show(ui, |ui| {
                        let inner_w = (ui.available_width() - 4.0).max(200.0);
                        ui.set_width(inner_w);
                        match section {
                            SettingsSection::General => {
                                render_general_section(ui, draft, &ctx.autostart, theme, commands);
                            }
                            SettingsSection::Security => {
                                render_security_section(
                                    ui,
                                    draft,
                                    ctx.allow_peers,
                                    ctx.allow_peer_input,
                                    theme,
                                    commands,
                                );
                            }
                            SettingsSection::Network => {
                                metrics.test_relay_button_rect = render_network_section(
                                    ui,
                                    draft,
                                    ctx.ca_pem_input,
                                    &ctx.relay_probe,
                                    theme,
                                    commands,
                                );
                            }
                            SettingsSection::Display => {
                                render_display_section(ui, draft, theme);
                            }
                            SettingsSection::Storage => {
                                render_storage_section(ui, draft, commands);
                            }
                        }
                    });
                });

            ui.add_space(6.0);
            let footer_resp = theme.card_frame().show(ui, |ui| {
                ui.set_width((ui.available_width() - 4.0).max(200.0));
                ui.horizontal(|ui| {
                    let relay_pending_restart = draft.relay_url_str.trim()
                        != ctx.active_relay_url.unwrap_or_default().trim()
                        || draft.relay_ca_cert_str.trim()
                            != ctx.active_relay_ca_cert.unwrap_or_default().trim();
                    if dirty {
                        status_pill(
                            ui,
                            "有未保存更改",
                            theme.warn.gamma_multiply(0.22),
                            theme.warn,
                        );
                        if relay_pending_restart {
                            ui.label(
                                egui::RichText::new("中继或私有 CA 变更保存后需重启生效")
                                    .size(11.5)
                                    .color(theme.text_muted),
                            );
                        }
                    } else {
                        ui.label(
                            egui::RichText::new("所有配置已保存")
                                .size(12.0)
                                .color(theme.text_muted),
                        );
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let save_btn = if dirty {
                            egui::Button::new(
                                egui::RichText::new("保存并应用")
                                    .color(egui::Color32::WHITE)
                                    .strong(),
                            )
                            .fill(theme.accent)
                        } else {
                            egui::Button::new("保存配置")
                        };
                        let resp = ui.add_enabled(dirty, save_btn);
                        metrics.save_button_rect = Some(resp.rect);
                        if resp.clicked() {
                            commands.push(SettingsCommand::Save);
                        }
                        if dirty && ui.button("放弃更改").clicked() {
                            commands.push(SettingsCommand::Discard);
                        }
                    });
                });
            });
            metrics.footer_rect = Some(footer_resp.response.rect);
        });
    });

    metrics
}
