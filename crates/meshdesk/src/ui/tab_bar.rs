//! 浏览器式单窗口多会话顶部标签栏（支持中键关闭、活跃高亮指示条与快捷键提示）。

use eframe::egui::{self, Color32, CornerRadius, Margin, Stroke};

use crate::state::actions::UiAction;
use crate::state::home::SettingsSection;
use crate::state::session::LinkPathKind;
use crate::state::tabs::{TabBarState, TabId};

use super::palette::UiTheme;

/// 渲染顶部多会话标签栏，返回本次交互产生的动作列表。
pub fn render_tab_bar(
    ctx: &egui::Context,
    tabs: &TabBarState,
    dark_mode: bool,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
) {
    egui::TopBottomPanel::top("meshdesk_top_tab_bar")
        .exact_height(38.0)
        .frame(
            egui::Frame::new()
                .fill(theme.bg_panel)
                .stroke(Stroke::new(1.0_f32, theme.border))
                .inner_margin(Margin::symmetric(10, 4)),
        )
        .show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                let right_controls_w = 104.0;
                let left_w = (ui.available_width() - right_controls_w).max(160.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(left_w, ui.available_height()),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        egui::ScrollArea::horizontal()
                            .id_salt("meshdesk_tab_bar_scroll")
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                            )
                            .show(ui, |ui| {
                                ui.horizontal_centered(|ui| {
                                    for (idx, entry) in tabs.tabs().iter().enumerate() {
                                        let is_active = tabs.active() == entry.id;
                                        let fill = if is_active {
                                            theme.bg_elevated
                                        } else {
                                            Color32::TRANSPARENT
                                        };
                                        let stroke = if is_active {
                                            Stroke::new(1.0_f32, theme.accent.gamma_multiply(0.65))
                                        } else {
                                            Stroke::NONE
                                        };
                                        let pill = egui::Frame::new()
                                            .fill(fill)
                                            .stroke(stroke)
                                            .corner_radius(CornerRadius::same(7))
                                            .inner_margin(Margin::symmetric(8, 3))
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 5.0;
                                                    if matches!(
                                                        entry.id,
                                                        TabId::Remote(_) | TabId::Files(_)
                                                    ) {
                                                        let dot_color = match entry.path {
                                                            LinkPathKind::DirectP2p => theme.ok,
                                                            LinkPathKind::Relay => theme.warn,
                                                            LinkPathKind::Connecting => {
                                                                theme.text_muted
                                                            }
                                                        };
                                                        let (rect, _) = ui.allocate_exact_size(
                                                            egui::vec2(7.0, 7.0),
                                                            egui::Sense::hover(),
                                                        );
                                                        ui.painter().circle_filled(
                                                            rect.center(),
                                                            3.5,
                                                            dot_color,
                                                        );
                                                    }
                                                    let label = egui::RichText::new(&entry.title)
                                                        .size(12.5)
                                                        .color(if is_active {
                                                            theme.text_primary
                                                        } else {
                                                            theme.text_muted
                                                        });
                                                    let path_hint = match entry.path {
                                                        LinkPathKind::DirectP2p => " · P2P 直连",
                                                        LinkPathKind::Relay => " · 中继转发",
                                                        LinkPathKind::Connecting => "",
                                                    };
                                                    let tip = if entry.closable {
                                                        format!(
                                                            "{}{path_hint}（Ctrl/Cmd+{} 切换 · 中键关闭）",
                                                            entry.title,
                                                            idx + 1
                                                        )
                                                    } else {
                                                        format!(
                                                            "{}（Ctrl/Cmd+{} 切换）",
                                                            entry.title,
                                                            idx + 1
                                                        )
                                                    };
                                                    let btn = ui
                                                        .add(egui::Button::new(label).frame(false))
                                                        .on_hover_text(tip);
                                                    if btn.clicked() {
                                                        actions
                                                            .push(UiAction::ActivateTab(entry.id));
                                                    }
                                                    if entry.closable && btn.middle_clicked() {
                                                        actions.push(UiAction::CloseTab(entry.id));
                                                    }
                                                    if entry.closable
                                                        && ui
                                                            .add(
                                                                egui::Button::new(
                                                                    egui::RichText::new("×")
                                                                        .size(13.0)
                                                                        .color(theme.text_muted),
                                                                )
                                                                .frame(false),
                                                            )
                                                            .on_hover_text(
                                                                "关闭标签并释放资源 (Ctrl/Cmd+W)",
                                                            )
                                                            .clicked()
                                                    {
                                                        actions.push(UiAction::CloseTab(entry.id));
                                                    }
                                                });
                                            });
                                        if entry.closable && pill.response.middle_clicked() {
                                            actions.push(UiAction::CloseTab(entry.id));
                                        }
                                    }

                                    if ui
                                        .small_button("+")
                                        .on_hover_text("回到主页新建远控连接 (Ctrl/Cmd+T)")
                                        .clicked()
                                    {
                                        actions.push(UiAction::ActivateTab(TabId::Home));
                                    }
                                });
                            });
                    },
                );

                // 右侧全局控制（深浅主题 / 设置标签）
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("设置")
                        .on_hover_text("打开全局设置标签页 (Ctrl/Cmd+,)")
                        .clicked()
                    {
                        actions.push(UiAction::OpenSettings(SettingsSection::General));
                    }
                    let theme_label = if dark_mode { "浅色" } else { "深色" };
                    if ui
                        .small_button(theme_label)
                        .on_hover_text("切换深色/浅色主题")
                        .clicked()
                    {
                        actions.push(UiAction::ToggleTheme);
                    }
                });
            });
        });
}
