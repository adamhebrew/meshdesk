//! 设置页 5 个分组详情视图（常规 / 安全与授权 / 网络与中继 / 显示与画质 / 存储与维护）。

use std::sync::OnceLock;

use eframe::egui;
use meshdesk_media::codec_backend::{
    CodecBackendCapabilities, CodecBackendPreference, detect_preferred_backend_for,
};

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
    ui.label(egui::RichText::new("无人值守与访问授权").size(15.0).strong());
    ui.add_space(6.0);
    ui.checkbox(
        &mut draft.host_unattended_access,
        "开启无人值守模式（凭固定访问口令或白名单免审批直连，支持锁屏/后台服务）",
    );
    let has_token = !draft.access_token_str.trim().is_empty()
        || !draft.host_access_token.trim().is_empty();
    let has_allowlist = !allow_peers.is_empty();
    if draft.host_unattended_access && !has_token && !has_allowlist {
        ui.label(
            egui::RichText::new(
                "安全提示：当前未设置访问口令也未添加白名单，无人值守直连将按安全策略拒绝；请至少配置口令或白名单之一。",
            )
            .size(11.5)
            .color(theme.warn),
        );
    } else if !draft.host_unattended_access {
        ui.label(
            egui::RichText::new("当前仅允许本机弹窗人工审批连接；无桌面界面/锁屏状态下将自动拒绝接入。")
                .size(11.5)
                .color(theme.text_muted),
        );
    }
    ui.add_space(8.0);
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
    ca_pem_input: &mut String,
    relay_probe: &RelayProbeView<'_>,
    theme: UiTheme,
    commands: &mut Vec<SettingsCommand>,
) -> Option<egui::Rect> {
    ui.label(egui::RichText::new("私有中继与网络").size(15.0).strong());
    ui.add_space(6.0);
    ui.label(
        egui::RichText::new(
            "支持域名 HTTPS（https://sync.example.com）、公网 IP 短周期证书（https://IP）或私有 CA 裸 IP（https://IP:8443）；留空使用公共中继。",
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
                .hint_text("https://sync.example.com 或 https://IP:8443"),
        );
        let probing = relay_probe.kind == RelayProbeUiKind::Probing;
        let label = if probing { "测试中..." } else { "测试中继连接" };
        let resp = ui.add_enabled(
            !probing,
            egui::Button::new(label).min_size(egui::vec2(test_btn_w, 28.0)),
        );
        test_btn_rect = Some(resp.rect);
        if resp.clicked() {
            let ca = (!draft.relay_ca_cert_str.trim().is_empty())
                .then(|| draft.relay_ca_cert_str.trim().to_string());
            commands.push(SettingsCommand::TestRelay {
                url: draft.relay_url_str.clone(),
                ca_cert: ca,
            });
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

    ui.add_space(10.0);
    ui.separator();
    ui.add_space(8.0);
    ui.label(
        egui::RichText::new("私有中继根 CA 证书（无域名私有 CA 模式可选）")
            .size(13.5)
            .strong(),
    );
    ui.label(
        egui::RichText::new(
            "使用 Let's Encrypt 公网 IP 证书或域名时请留空；使用自建私有 CA 时可填本地 .crt/.pem 路径或直接粘贴 PEM 导入。",
        )
        .size(11.5)
        .color(theme.text_muted),
    );
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let clear_w = if draft.relay_ca_cert_str.trim().is_empty() {
            0.0
        } else {
            58.0 + spacing
        };
        let path_w = (ui.available_width() - clear_w - 4.0).max(160.0);
        ui.add_sized(
            [path_w, 26.0],
            egui::TextEdit::singleline(&mut draft.relay_ca_cert_str)
                .hint_text("可选：本地 ca.crt / relay-ca.crt 文件路径"),
        );
        if !draft.relay_ca_cert_str.trim().is_empty()
            && ui.add_sized([54.0, 26.0], egui::Button::new("清空")).clicked()
        {
            draft.relay_ca_cert_str.clear();
        }
    });
    ui.add_space(4.0);
    egui::CollapsingHeader::new("粘贴私有 CA PEM 证书并导入")
        .id_salt("relay_ca_pem_import")
        .show(ui, |ui| {
            ui.add_sized(
                [(ui.available_width() - 4.0).max(180.0), 86.0],
                egui::TextEdit::multiline(ca_pem_input)
                    .code_editor()
                    .hint_text("-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----"),
            );
            ui.add_space(4.0);
            let has_pem = !ca_pem_input.trim().is_empty();
            if ui
                .add_enabled(has_pem, egui::Button::new("验证并保存为本地 CA"))
                .clicked()
            {
                commands.push(SettingsCommand::ImportRelayCaPem(ca_pem_input.clone()));
            }
        });

    ui.add_space(8.0);
    ui.checkbox(&mut draft.client_auto_reconnect, "断线时自动重连");
    test_btn_rect
}

fn cached_platform_codec_caps() -> CodecBackendCapabilities {
    static CAPS: OnceLock<CodecBackendCapabilities> = OnceLock::new();
    *CAPS.get_or_init(|| detect_preferred_backend_for(CodecBackendPreference::Auto))
}

pub(super) fn render_display_section(ui: &mut egui::Ui, draft: &mut ConfigDraft, theme: UiTheme) {
    ui.label(egui::RichText::new("显示与画质默认值").size(15.0).strong());
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label("最大编码宽度（0=原生4K）：");
        ui.add(egui::DragValue::new(&mut draft.client_max_width).range(0..=3840));
    });
    ui.horizontal(|ui| {
        ui.label("目标帧率 (FPS，默认 60，可选 120)：");
        ui.add(egui::Slider::new(&mut draft.client_fps, 15..=120));
    });
    ui.horizontal(|ui| {
        ui.label("目标码率 (kbps)：");
        ui.add(egui::Slider::new(&mut draft.client_bitrate_kbps, 1500..=50000));
    });
    ui.checkbox(&mut draft.client_auto_aspect_snap, "窗口自动贴合远端纵横比");
    ui.checkbox(&mut draft.client_match_host_display_mode, "自动匹配被控端原生分辨率模式");
    ui.add_space(8.0);
    ui.separator();
    ui.add_space(6.0);
    ui.label(egui::RichText::new("硬件编解码加速 (H.264)").size(14.0).strong());
    let caps = cached_platform_codec_caps();
    ui.horizontal_wrapped(|ui| {
        let (col, badge) = if caps.hardware_accelerated {
            (theme.ok, format!("可用：{}", caps.kind.display_label()))
        } else {
            (theme.text_muted, format!("当前：{}", caps.kind.display_label()))
        };
        status_pill(ui, &badge, col.gamma_multiply(0.18), col);
        ui.label(egui::RichText::new("（优先硬编/硬解，异常自动回退 OpenH264）").size(11.5).color(theme.text_muted));
    });
    ui.horizontal_wrapped(|ui| {
        ui.label("编解码后端策略：");
        let active = CodecBackendPreference::parse(&draft.codec_backend).as_str();
        for (val, label) in [("auto", "自动（硬件优先）"), ("hw", "仅硬件加速"), ("sw", "强制软件 OpenH264")] {
            if ui.selectable_label(active == val, label).clicked() { draft.codec_backend = val.to_string(); }
        }
    });
    ui.label(egui::RichText::new("保存后对新会话生效；环境变量 MESHDESK_CODEC_BACKEND 优先级高于此处配置。").size(11.5).color(theme.text_muted));
}

pub(super) fn render_storage_section(ui: &mut egui::Ui, draft: &mut ConfigDraft, commands: &mut Vec<SettingsCommand>) {
    ui.label(egui::RichText::new("存储配额与清理").size(15.0).strong());
    ui.add_space(6.0);
    ui.horizontal(|ui| { ui.label("共享目录上限 (MiB)："); ui.add(egui::DragValue::new(&mut draft.host_max_transfer_dir_mb).range(16..=16384)); });
    ui.horizontal(|ui| { ui.label("截图目录上限 (MiB)："); ui.add(egui::DragValue::new(&mut draft.client_max_screenshots_mb).range(10..=4096)); });
    ui.add_space(8.0);
    if ui.button("立即清理残留分片与超限缓存").clicked() { commands.push(SettingsCommand::ManualCleanup); }
}
