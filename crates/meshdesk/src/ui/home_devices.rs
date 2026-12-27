//! 主页右侧远控连接栏与设备卡片/列表区（参照 RustDesk 主工作区）。

use eframe::egui;

use crate::state::actions::UiAction;
use crate::state::home::{HomeSubTab, HomeUiState, HomeViewMode, SettingsSection};

use super::palette::{UiTheme, short_peer_label, status_pill};

/// 供右侧设备区渲染的只读设备摘要条目。
pub struct DeviceCardItem<'a> {
    pub index: usize,
    pub name: &'a str,
    pub peer_id: &'a str,
    pub group: &'a str,
    pub note: &'a str,
    pub pinned: bool,
}

/// 右侧工作区向外发出的非状态机直接交互（如触发探测或收藏切换）。
#[derive(Debug, Clone)]
pub enum HomeDeviceCommand {
    PingTarget(String),
    TogglePin(usize),
}

pub fn render_home_devices(
    ui: &mut egui::Ui,
    quick_target: &mut String,
    home: &HomeUiState,
    devices: &[DeviceCardItem<'_>],
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
    commands: &mut Vec<HomeDeviceCommand>,
) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 10.0;

        // 顶部连接条
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("控制远程桌面")
                    .size(16.0)
                    .strong()
                    .color(theme.text_primary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("画质默认设置").clicked() {
                    actions.push(UiAction::OpenSettings(SettingsSection::Display));
                }
            });
        });

        ui.horizontal(|ui| {
            let input = ui.add_sized(
                [(ui.available_width() - 255.0).max(160.0), 32.0],
                egui::TextEdit::singleline(quick_target)
                    .hint_text("输入设备别名、短码 (MD-XXXX-XXXX)、节点 ID 或凭证，按 Enter 连接..."),
            );
            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let target = quick_target.trim().to_string();

            if (enter || ui.add_sized([60.0, 32.0], egui::Button::new("连接")).clicked())
                && !target.is_empty()
            {
                actions.push(UiAction::OpenRemote {
                    display_name: short_peer_label(&target),
                    peer_id: target.clone(),
                    view_only: false,
                });
            }
            if ui.add_sized([62.0, 32.0], egui::Button::new("传文件")).clicked() && !target.is_empty()
            {
                actions.push(UiAction::OpenFiles {
                    display_name: short_peer_label(&target),
                    peer_id: target.clone(),
                });
            }
            if ui.add_sized([62.0, 32.0], egui::Button::new("仅观看")).clicked() && !target.is_empty()
            {
                actions.push(UiAction::OpenRemote {
                    display_name: short_peer_label(&target),
                    peer_id: target.clone(),
                    view_only: true,
                });
            }
            if ui.add_sized([52.0, 32.0], egui::Button::new("测速")).clicked() && !target.is_empty()
            {
                commands.push(HomeDeviceCommand::PingTarget(target));
            }
        });

        // 子标签切换 + 搜索过滤 + 视图切换
        ui.horizontal(|ui| {
            for (tab, label) in [
                (HomeSubTab::Recent, "最近会话"),
                (HomeSubTab::Favorites, "收藏"),
                (HomeSubTab::AddressBook, "设备簿"),
            ] {
                if ui.selectable_label(home.sub_tab == tab, label).clicked() {
                    actions.push(UiAction::SetHomeSubTab(tab));
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let is_grid = home.view_mode == HomeViewMode::Grid;
                if ui.selectable_label(!is_grid, "列表").clicked() {
                    actions.push(UiAction::SetHomeViewMode(HomeViewMode::List));
                }
                if ui.selectable_label(is_grid, "卡片").clicked() {
                    actions.push(UiAction::SetHomeViewMode(HomeViewMode::Grid));
                }
                let mut kw = home.search_keyword.clone();
                if ui
                    .add_sized(
                        [150.0, 24.0],
                        egui::TextEdit::singleline(&mut kw).hint_text("筛选设备..."),
                    )
                    .changed()
                {
                    actions.push(UiAction::SetHomeSearch(kw));
                }
            });
        });

        ui.separator();

        // 设备卡片或列表区
        egui::ScrollArea::vertical().show(ui, |ui| {
            let filtered: Vec<&DeviceCardItem<'_>> = devices
                .iter()
                .filter(|d| {
                    if home.sub_tab == HomeSubTab::Favorites && !d.pinned {
                        return false;
                    }
                    let kw = home.search_keyword.trim().to_ascii_lowercase();
                    kw.is_empty()
                        || d.name.to_ascii_lowercase().contains(&kw)
                        || d.peer_id.to_ascii_lowercase().contains(&kw)
                        || d.group.to_ascii_lowercase().contains(&kw)
                })
                .collect();

            if filtered.is_empty() {
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new("暂无匹配设备，可在上方直接输入远端节点 ID 发起连接")
                            .color(theme.text_muted),
                    );
                });
                return;
            }

            if home.view_mode == HomeViewMode::Grid {
                egui::Grid::new("home_device_grid")
                    .num_columns(2)
                    .spacing([12.0, 12.0])
                    .show(ui, |ui| {
                        for (i, dev) in filtered.iter().enumerate() {
                            render_device_card(ui, dev, theme, actions, commands);
                            if i % 2 == 1 {
                                ui.end_row();
                            }
                        }
                    });
            } else {
                for dev in filtered {
                    render_device_row(ui, dev, theme, actions, commands);
                }
            }
        });
    });
}

fn render_device_card(
    ui: &mut egui::Ui,
    dev: &DeviceCardItem<'_>,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
    commands: &mut Vec<HomeDeviceCommand>,
) {
    theme.card_frame().show(ui, |ui| {
        ui.set_min_width(250.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(dev.name)
                    .strong()
                    .size(14.0)
                    .color(theme.text_primary),
            );
            status_pill(ui, dev.group, theme.bg_elevated, theme.text_muted);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let star = if dev.pinned { "★" } else { "☆" };
                if ui.small_button(star).clicked() {
                    commands.push(HomeDeviceCommand::TogglePin(dev.index));
                }
            });
        });
        ui.label(
            egui::RichText::new(short_peer_label(dev.peer_id))
                .monospace()
                .size(11.0)
                .color(theme.text_muted),
        );
        if !dev.note.is_empty() {
            ui.label(egui::RichText::new(dev.note).size(11.0).color(theme.text_muted));
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if ui.button("远控").clicked() {
                actions.push(UiAction::OpenRemote {
                    peer_id: dev.peer_id.to_string(),
                    display_name: dev.name.to_string(),
                    view_only: false,
                });
            }
            if ui.button("文件").clicked() {
                actions.push(UiAction::OpenFiles {
                    peer_id: dev.peer_id.to_string(),
                    display_name: dev.name.to_string(),
                });
            }
            if ui.button("仅看").clicked() {
                actions.push(UiAction::OpenRemote {
                    peer_id: dev.peer_id.to_string(),
                    display_name: dev.name.to_string(),
                    view_only: true,
                });
            }
            if ui.small_button("测速").clicked() {
                commands.push(HomeDeviceCommand::PingTarget(dev.peer_id.to_string()));
            }
        });
    });
}

fn render_device_row(
    ui: &mut egui::Ui,
    dev: &DeviceCardItem<'_>,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
    commands: &mut Vec<HomeDeviceCommand>,
) {
    theme.card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            if ui.small_button(if dev.pinned { "★" } else { "☆" }).clicked() {
                commands.push(HomeDeviceCommand::TogglePin(dev.index));
            }
            ui.label(egui::RichText::new(dev.name).strong());
            ui.label(
                egui::RichText::new(short_peer_label(dev.peer_id))
                    .monospace()
                    .color(theme.text_muted),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("测速").clicked() {
                    commands.push(HomeDeviceCommand::PingTarget(dev.peer_id.to_string()));
                }
                if ui.small_button("文件").clicked() {
                    actions.push(UiAction::OpenFiles {
                        peer_id: dev.peer_id.to_string(),
                        display_name: dev.name.to_string(),
                    });
                }
                if ui.button("连接").clicked() {
                    actions.push(UiAction::OpenRemote {
                        peer_id: dev.peer_id.to_string(),
                        display_name: dev.name.to_string(),
                        view_only: false,
                    });
                }
            });
        });
    });
}
