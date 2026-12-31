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

/// 主页远端节点测速结果只读视图。
#[derive(Debug, Clone, Copy)]
pub enum PeerProbeView<'a> {
    Idle,
    Loading(&'a str),
    Ok {
        path_kind: &'a str,
        path_detail: &'a str,
        rtt_ms: f64,
    },
    Err(&'a str),
}

/// 右侧工作区向外发出的非状态机直接交互（如触发探测或收藏切换）。
#[derive(Debug, Clone)]
pub enum HomeDeviceCommand {
    PingTarget(String),
    TogglePin(usize),
}

/// 布局几何指标（供无头单测断言按钮不超出父容器右边界且互不重叠）。
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct HomeDevicesLayoutMetrics {
    pub container_rect: Option<egui::Rect>,
    pub connect_bar_buttons: Vec<egui::Rect>,
}

#[allow(clippy::too_many_arguments)]
pub fn render_home_devices(
    ui: &mut egui::Ui,
    quick_target: &mut String,
    home: &HomeUiState,
    probe: PeerProbeView<'_>,
    devices: &[DeviceCardItem<'_>],
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
    commands: &mut Vec<HomeDeviceCommand>,
) -> HomeDevicesLayoutMetrics {
    let mut metrics = HomeDevicesLayoutMetrics::default();

    let outer = ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 10.0;
        let avail_w = ui.available_width();
        ui.set_width(avail_w);

        // 顶部连接条标题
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

        // 响应式远控连接条：精确扣除按钮宽度与 4 个水平间距，杜绝「测速」按钮与边框重叠
        let spacing_x = ui.spacing().item_spacing.x;
        let btn_widths = [58.0_f32, 62.0, 62.0, 52.0];
        let buttons_total_w = btn_widths.iter().sum::<f32>() + spacing_x * 4.0 + 4.0;
        let single_row_input_w = avail_w - buttons_total_w;

        let mut render_action_buttons =
            |ui: &mut egui::Ui, enter: bool, target: &str, out_rects: &mut Vec<egui::Rect>| {
                let ok = !target.is_empty();
                if !ok {
                    ui.disable();
                }
                let cbtn = if ok {
                    egui::Button::new(egui::RichText::new("连接").strong().color(egui::Color32::WHITE))
                        .fill(theme.accent)
                } else {
                    egui::Button::new("连接")
                };
                let r1 = ui.add_sized([btn_widths[0], 32.0], cbtn);
                out_rects.push(r1.rect);
                if (enter || r1.clicked()) && ok {
                    actions.push(UiAction::OpenRemote {
                        display_name: short_peer_label(target),
                        peer_id: target.to_string(),
                        view_only: false,
                    });
                }
                let r2 = ui.add_sized([btn_widths[1], 32.0], egui::Button::new("传文件"));
                out_rects.push(r2.rect);
                if r2.clicked() && ok {
                    actions.push(UiAction::OpenFiles {
                        display_name: short_peer_label(target),
                        peer_id: target.to_string(),
                    });
                }
                let r3 = ui.add_sized([btn_widths[2], 32.0], egui::Button::new("仅观看"));
                out_rects.push(r3.rect);
                if r3.clicked() && ok {
                    actions.push(UiAction::OpenRemote {
                        display_name: short_peer_label(target),
                        peer_id: target.to_string(),
                        view_only: true,
                    });
                }
                let r4 = ui.add_sized([btn_widths[3], 32.0], egui::Button::new("测速"));
                out_rects.push(r4.rect);
                if r4.clicked() && ok {
                    commands.push(HomeDeviceCommand::PingTarget(target.to_string()));
                }
            };

        if single_row_input_w >= 180.0 {
            ui.horizontal(|ui| {
                let input = ui.add_sized(
                    [single_row_input_w, 32.0],
                    egui::TextEdit::singleline(quick_target).hint_text(
                        "输入设备别名、短码 (MD-XXXX-XXXX)、节点 ID 或凭证，按 Enter 连接...",
                    ),
                );
                let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let target = quick_target.trim().to_string();
                render_action_buttons(ui, enter, &target, &mut metrics.connect_bar_buttons);
            });
        } else {
            let input = ui.add_sized(
                [avail_w, 32.0],
                egui::TextEdit::singleline(quick_target).hint_text(
                    "输入设备别名、短码 (MD-XXXX-XXXX)、节点 ID 或凭证，按 Enter 连接...",
                ),
            );
            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let target = quick_target.trim().to_string();
            ui.horizontal(|ui| {
                render_action_buttons(ui, enter, &target, &mut metrics.connect_bar_buttons);
            });
        }

        // Peer 测速实时结果条
        render_peer_probe_banner(ui, probe, theme);

        // 子标签切换 + 搜索过滤 + 视图切换
        ui.horizontal_wrapped(|ui| {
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
                if !home.search_keyword.is_empty()
                    && ui.small_button("×").on_hover_text("清空筛选").clicked()
                {
                    actions.push(UiAction::SetHomeSearch(String::new()));
                }
                let mut kw = home.search_keyword.clone();
                if ui
                    .add_sized(
                        [140.0, 24.0],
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
                let grid_w = ui.available_width();
                let cols = if grid_w >= 540.0 { 2 } else { 1 };
                let col_w = ((grid_w - if cols == 2 { 12.0 } else { 0.0 }) / cols as f32).max(200.0);
                egui::Grid::new("home_device_grid")
                    .num_columns(cols)
                    .spacing([12.0, 12.0])
                    .show(ui, |ui| {
                        for (i, dev) in filtered.iter().enumerate() {
                            render_device_card(ui, dev, col_w, theme, actions, commands);
                            if cols == 1 || i % 2 == 1 {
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

    metrics.container_rect = Some(outer.response.rect);
    metrics
}

fn render_peer_probe_banner(ui: &mut egui::Ui, probe: PeerProbeView<'_>, theme: UiTheme) {
    match probe {
        PeerProbeView::Idle => {}
        PeerProbeView::Loading(msg) => {
            theme.card_frame().show(ui, |ui| {
                ui.set_width((ui.available_width() - 4.0).max(160.0));
                ui.horizontal_wrapped(|ui| {
                    status_pill(ui, "测速中", theme.accent.gamma_multiply(0.2), theme.accent);
                    ui.label(egui::RichText::new(msg).size(12.0).color(theme.text_muted));
                });
            });
        }
        PeerProbeView::Ok {
            path_kind,
            path_detail,
            rtt_ms,
        } => {
            theme.card_frame().show(ui, |ui| {
                ui.set_width((ui.available_width() - 4.0).max(160.0));
                ui.horizontal_wrapped(|ui| {
                    let col = if path_kind.contains("DIRECT") || path_kind.contains("直连") {
                        theme.ok
                    } else {
                        theme.warn
                    };
                    status_pill(
                        ui,
                        &format!("{path_kind} · {rtt_ms:.1} ms"),
                        col.gamma_multiply(0.2),
                        col,
                    );
                    ui.label(
                        egui::RichText::new(path_detail)
                            .size(11.5)
                            .color(theme.text_muted),
                    );
                });
            });
        }
        PeerProbeView::Err(msg) => {
            theme.card_frame().show(ui, |ui| {
                ui.set_width((ui.available_width() - 4.0).max(160.0));
                ui.horizontal_wrapped(|ui| {
                    status_pill(ui, "测速失败", theme.danger.gamma_multiply(0.2), theme.danger);
                    ui.label(egui::RichText::new(msg).size(12.0).color(theme.danger));
                });
            });
        }
    }
}

fn render_device_card(
    ui: &mut egui::Ui,
    dev: &DeviceCardItem<'_>,
    col_w: f32,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
    commands: &mut Vec<HomeDeviceCommand>,
) {
    let card = theme.card_frame().show(ui, |ui| {
        ui.set_width((col_w - 26.0).max(180.0));
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(dev.name).strong().size(14.0).color(theme.text_primary));
            status_pill(ui, dev.group, theme.bg_elevated, theme.text_muted);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button(if dev.pinned { "★" } else { "☆" }).clicked() {
                    commands.push(HomeDeviceCommand::TogglePin(dev.index));
                }
            });
        });
        ui.label(egui::RichText::new(short_peer_label(dev.peer_id)).monospace().size(11.0).color(theme.text_muted));
        if !dev.note.is_empty() {
            ui.label(egui::RichText::new(dev.note).size(11.0).color(theme.text_muted));
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if ui.button("远控").clicked() {
                actions.push(UiAction::OpenRemote { peer_id: dev.peer_id.to_string(), display_name: dev.name.to_string(), view_only: false });
            }
            if ui.button("文件").clicked() {
                actions.push(UiAction::OpenFiles { peer_id: dev.peer_id.to_string(), display_name: dev.name.to_string() });
            }
            if ui.button("仅看").clicked() {
                actions.push(UiAction::OpenRemote { peer_id: dev.peer_id.to_string(), display_name: dev.name.to_string(), view_only: true });
            }
            if ui.small_button("测速").clicked() {
                commands.push(HomeDeviceCommand::PingTarget(dev.peer_id.to_string()));
            }
        });
    });
    if card.response.interact(egui::Sense::click()).on_hover_text("双击快速发起远控").double_clicked() {
        actions.push(UiAction::OpenRemote { peer_id: dev.peer_id.to_string(), display_name: dev.name.to_string(), view_only: false });
    }
}

fn render_device_row(
    ui: &mut egui::Ui,
    dev: &DeviceCardItem<'_>,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
    commands: &mut Vec<HomeDeviceCommand>,
) {
    let row = theme.card_frame().show(ui, |ui| {
        ui.set_width((ui.available_width() - 4.0).max(200.0));
        ui.horizontal(|ui| {
            if ui.small_button(if dev.pinned { "★" } else { "☆" }).clicked() {
                commands.push(HomeDeviceCommand::TogglePin(dev.index));
            }
            ui.label(egui::RichText::new(dev.name).strong());
            ui.label(egui::RichText::new(short_peer_label(dev.peer_id)).monospace().color(theme.text_muted));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("测速").clicked() {
                    commands.push(HomeDeviceCommand::PingTarget(dev.peer_id.to_string()));
                }
                if ui.small_button("文件").clicked() {
                    actions.push(UiAction::OpenFiles { peer_id: dev.peer_id.to_string(), display_name: dev.name.to_string() });
                }
                if ui.button("连接").clicked() {
                    actions.push(UiAction::OpenRemote { peer_id: dev.peer_id.to_string(), display_name: dev.name.to_string(), view_only: false });
                }
            });
        });
    });
    if row.response.interact(egui::Sense::click()).on_hover_text("双击快速发起远控").double_clicked() {
        actions.push(UiAction::OpenRemote { peer_id: dev.peer_id.to_string(), display_name: dev.name.to_string(), view_only: false });
    }
}
