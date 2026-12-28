//! 设置页 5 个分组详情视图（常规 / 安全与授权 / 网络与中继 / 显示与画质 / 存储与维护）。

use eframe::egui;

use crate::console_state::ConfigDraft;

use super::palette::{UiTheme, short_peer_label, status_pill};
use super::settings_view::{AutostartView, RelayProbeUiKind, RelayProbeView, SettingsCommand};

pub(super) fn render_general_section(
    ui: &mut egui::Ui,
    draft: &mut ConfigDraft,
    autostart: &AutostartView<'_>,
    theme: UiTheme,
    commands: &mut Vec<SettingsCommand>,
) {
    ui.label(egui::RichText::new("常规与被控权限").size(15.0).strong());
    ui.add_space(6.0);
    ui.checkbox(&mut draft.host_enabled, "允许本机作为被控端接受连接");
    ui.checkbox(&mut draft.host_allow_input, "允许远端接管本机键鼠");
    ui.checkbox(&mut draft.host_audio, "允许回传本机系统音频");
    ui.checkbox(&mut draft.host_clipboard, "允许双向剪贴板同步");
    ui.checkbox(&mut draft.host_file_transfer, "允许远端文件传输");

    ui.add_space(12.0);
    ui.separator();
    ui.add_space(8.0);
    ui.label(egui::RichText::new("开机后台自启").size(14.0).strong());
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        let (pill_col, pill_txt) = if autostart.running {
            (theme.ok, autostart.state)
        } else if autostart.installed {
            (theme.warn, autostart.state)
        } else {
            (theme.text_muted, autostart.state)
        };
        status_pill(ui, pill_txt, pill_col.gamma_multiply(0.18), pill_col);
        if !autostart.detail.is_empty() {
            ui.label(
                egui::RichText::new(autostart.detail)
                    .size(11.5)
                    .color(theme.text_muted),
            );
        }
    });
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        let can_act = autostart.supported && !autostart.busy;
        if ui
            .add_enabled(can_act, egui::Button::new("安装并开启自启"))
            .clicked()
        {
            commands.push(SettingsCommand::InstallAutostart);
        }
        if ui
            .add_enabled(
                can_act && autostart.installed,
                egui::Button::new("停止并卸载自启"),
            )
            .clicked()
        {
            commands.push(SettingsCommand::UninstallAutostart);
        }
    });
}

pub(super) fn render_security_section(
    ui: &mut egui::Ui,
    draft: &mut ConfigDraft,
    allow_peers: &[String],
    allow_peer_input: &mut String,
    theme: UiTheme,
    commands: &mut Vec<SettingsCommand>,
) {
    ui.label(egui::RichText::new("访问口令与安全").size(15.0).strong());
    ui.add_space(6.0);
    let field_w = (ui.available_width() - 120.0).clamp(180.0, 360.0);
    ui.horizontal(|ui| {
        ui.label("全局访问口令：");
        ui.add_sized(
            [field_w, 26.0],
            egui::TextEdit::singleline(&mut draft.access_token_str).password(true),
        );
    });
    ui.horizontal(|ui| {
        ui.label("被控专属口令：");
        ui.add_sized(
            [field_w, 26.0],
            egui::TextEdit::singleline(&mut draft.host_access_token).password(true),
        );
    });

    ui.add_space(12.0);
    ui.separator();
    ui.add_space(8.0);
    ui.label(
        egui::RichText::new(format!("信任设备白名单（当前 {} 台）", allow_peers.len()))
            .size(14.0)
            .strong(),
    );
    ui.label(
        egui::RichText::new("留空表示不限制来源；添加后仅允许列表内的节点 ID 连入本机。")
            .size(11.5)
            .color(theme.text_muted),
    );
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let input_w = (ui.available_width() - 72.0).max(160.0);
        let resp = ui.add_sized(
            [input_w, 26.0],
            egui::TextEdit::singleline(allow_peer_input)
                .hint_text("输入远端节点 ID（支持逗号或空格批量粘贴）"),
        );
        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let raw = allow_peer_input.trim().to_string();
        if (enter || ui.add_sized([60.0, 26.0], egui::Button::new("添加")).clicked())
            && !raw.is_empty()
        {
            commands.push(SettingsCommand::AddAllowPeers(raw));
            allow_peer_input.clear();
        }
    });
    if !allow_peers.is_empty() {
        ui.add_space(6.0);
        for (idx, peer) in allow_peers.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("{}  ({})", short_peer_label(peer), peer))
                        .monospace()
                        .size(11.5),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("移除").clicked() {
                        commands.push(SettingsCommand::RemoveAllowPeer(idx));
                    }
                });
            });
        }
    }
}

pub(super) fn render_network_section(
    ui: &mut egui::Ui,
    draft: &mut ConfigDraft,
    relay_probe: &RelayProbeView<'_>,
    theme: UiTheme,
    commands: &mut Vec<SettingsCommand>,
) -> Option<egui::Rect> {
    ui.label(egui::RichText::new("私有中继与网络").size(15.0).strong());
    ui.add_space(6.0);
    ui.label(
        egui::RichText::new(
            "支持 443 HTTPS 隐蔽反代（https://sync.example.com）或裸 IP 直连（http://IP:3340）；留空使用公共中继。",
        )
        .size(11.5)
        .color(theme.text_muted),
    );
    ui.add_space(6.0);

    let spacing = ui.spacing().item_spacing.x;
    let test_btn_w = 104.0;
    let input_w = (ui.available_width() - test_btn_w - spacing - 4.0).max(160.0);
    let mut test_btn_rect = None;

    ui.horizontal(|ui| {
        ui.add_sized(
            [input_w, 28.0],
            egui::TextEdit::singleline(&mut draft.relay_url_str)
                .hint_text("https://sync.example.com 或 http://IP:3340"),
        );
        let probing = relay_probe.kind == RelayProbeUiKind::Probing;
        let label = if probing { "测试中..." } else { "测试中继连接" };
        let resp = ui.add_enabled(
            !probing,
            egui::Button::new(label).min_size(egui::vec2(test_btn_w, 28.0)),
        );
        test_btn_rect = Some(resp.rect);
        if resp.clicked() {
            commands.push(SettingsCommand::TestRelay(draft.relay_url_str.clone()));
        }
    });

    ui.add_space(6.0);
    match relay_probe.kind {
        RelayProbeUiKind::Idle => {}
        RelayProbeUiKind::Probing => {
            ui.horizontal_wrapped(|ui| {
                status_pill(ui, "探测中", theme.accent.gamma_multiply(0.2), theme.accent);
                ui.label(
                    egui::RichText::new(format!(
                        "正在验证 {} 的 WebSocket /relay 握手...",
                        relay_probe.tested_url
                    ))
                    .size(11.5)
                    .color(theme.text_muted),
                );
            });
        }
        RelayProbeUiKind::Ok(ms) => {
            ui.horizontal_wrapped(|ui| {
                status_pill(
                    ui,
                    &format!("连接成功 · {ms} ms"),
                    theme.ok.gamma_multiply(0.2),
                    theme.ok,
                );
                ui.label(
                    egui::RichText::new(relay_probe.detail)
                        .size(11.5)
                        .color(theme.text_muted),
                );
            });
        }
        RelayProbeUiKind::Err => {
            ui.horizontal_wrapped(|ui| {
                status_pill(ui, "连接失败", theme.danger.gamma_multiply(0.2), theme.danger);
                ui.label(
                    egui::RichText::new(relay_probe.detail)
                        .size(11.5)
                        .color(theme.danger),
                );
            });
        }
    }

    let trimmed = draft.relay_url_str.trim();
    let verified_for_current = matches!(relay_probe.kind, RelayProbeUiKind::Ok(_))
        && relay_probe.tested_url.trim_end_matches('/') == trimmed.trim_end_matches('/');
    if !trimmed.is_empty() && !verified_for_current && relay_probe.kind != RelayProbeUiKind::Probing
    {
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(
                "提示：当前中继地址尚未通过连接测试，但你仍可直接点击底部「保存并应用」。",
            )
            .size(11.5)
            .color(theme.warn),
        );
    }

    ui.add_space(8.0);
    ui.checkbox(&mut draft.client_auto_reconnect, "断线时自动重连");
    test_btn_rect
}

pub(super) fn render_display_section(ui: &mut egui::Ui, draft: &mut ConfigDraft) {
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

pub(super) fn render_storage_section(
    ui: &mut egui::Ui,
    draft: &mut ConfigDraft,
    commands: &mut Vec<SettingsCommand>,
) {
    ui.label(egui::RichText::new("存储配额与清理").size(15.0).strong());
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label("共享目录上限 (MiB)：");
        ui.add(egui::DragValue::new(&mut draft.host_max_transfer_dir_mb).range(16..=16384));
    });
    ui.horizontal(|ui| {
        ui.label("截图目录上限 (MiB)：");
        ui.add(egui::DragValue::new(&mut draft.client_max_screenshots_mb).range(10..=4096));
    });
    ui.add_space(8.0);
    if ui.button("立即清理残留分片与超限缓存").clicked() {
        commands.push(SettingsCommand::ManualCleanup);
    }
}
