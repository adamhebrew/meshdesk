//! 独立「设置」标签页（左侧分组导航：常规 / 安全 / 网络 / 显示 / 存储）。

use eframe::egui;

use crate::console_state::ConfigDraft;
use crate::state::actions::UiAction;
use crate::state::home::SettingsSection;

use super::palette::UiTheme;

/// 设置页向宿主壳层发出的持久化/维护指令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsCommand {
    Save,
    Discard,
    ManualCleanup,
}

pub fn render_settings_view(
    ui: &mut egui::Ui,
    section: SettingsSection,
    draft: &mut ConfigDraft,
    dirty: bool,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
    commands: &mut Vec<SettingsCommand>,
) {
    ui.horizontal(|ui| {
        // 左侧分组菜单
        ui.vertical(|ui| {
            ui.set_width(150.0);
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
            ui.add_space(16.0);
            if dirty {
                if ui.button("保存并热重载").clicked() {
                    commands.push(SettingsCommand::Save);
                }
                if ui.small_button("放弃更改").clicked() {
                    commands.push(SettingsCommand::Discard);
                }
            }
        });

        ui.separator();

        // 右侧配置项详情
        egui::ScrollArea::vertical().show(ui, |ui| {
            theme.card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                match section {
                    SettingsSection::General => {
                        ui.label(egui::RichText::new("常规与被控权限").size(15.0).strong());
                        ui.add_space(6.0);
                        ui.checkbox(&mut draft.host_enabled, "允许本机作为被控端接受连接");
                        ui.checkbox(&mut draft.host_allow_input, "允许远端接管本机键鼠");
                        ui.checkbox(&mut draft.host_audio, "允许回传本机系统音频");
                        ui.checkbox(&mut draft.host_clipboard, "允许双向剪贴板同步");
                        ui.checkbox(&mut draft.host_file_transfer, "允许远端文件传输");
                    }
                    SettingsSection::Security => {
                        ui.label(egui::RichText::new("访问口令与安全").size(15.0).strong());
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("全局访问口令：");
                            ui.add(
                                egui::TextEdit::singleline(&mut draft.access_token_str)
                                    .password(true),
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.label("被控专属口令：");
                            ui.add(
                                egui::TextEdit::singleline(&mut draft.host_access_token)
                                    .password(true),
                            );
                        });
                    }
                    SettingsSection::Network => {
                        ui.label(egui::RichText::new("私有中继与网络").size(15.0).strong());
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("自定义 Relay URL：");
                            ui.text_edit_singleline(&mut draft.relay_url_str);
                        });
                        ui.checkbox(&mut draft.client_auto_reconnect, "断线时自动重连");
                    }
                    SettingsSection::Display => {
                        ui.label(egui::RichText::new("显示与画质默认值").size(15.0).strong());
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("最大编码宽度（0=原生4K）：");
                            ui.add(egui::DragValue::new(&mut draft.client_max_width).range(0..=3840));
                        });
                        ui.horizontal(|ui| {
                            ui.label("目标帧率 (FPS)：");
                            ui.add(egui::Slider::new(&mut draft.client_fps, 15..=60));
                        });
                        ui.horizontal(|ui| {
                            ui.label("目标码率 (kbps)：");
                            ui.add(egui::Slider::new(
                                &mut draft.client_bitrate_kbps,
                                1500..=16000,
                            ));
                        });
                        ui.checkbox(&mut draft.client_auto_aspect_snap, "窗口自动贴合远端纵横比");
                        ui.checkbox(
                            &mut draft.client_match_host_display_mode,
                            "自动匹配被控端原生分辨率模式",
                        );
                    }
                    SettingsSection::Storage => {
                        ui.label(egui::RichText::new("存储配额与清理").size(15.0).strong());
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label("共享目录上限 (MiB)：");
                            ui.add(
                                egui::DragValue::new(&mut draft.host_max_transfer_dir_mb)
                                    .range(128..=65536),
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.label("截图目录上限 (MiB)：");
                            ui.add(
                                egui::DragValue::new(&mut draft.client_max_screenshots_mb)
                                    .range(32..=4096),
                            );
                        });
                        ui.add_space(8.0);
                        if ui.button("立即清理残留分片与超限缓存").clicked() {
                            commands.push(SettingsCommand::ManualCleanup);
                        }
                    }
                }
            });
        });
    });
}
