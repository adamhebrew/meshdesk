//! RustDesk 风格远控会话顶部居中悬浮工具栏（可固定/收起、多屏切换、画质/操作二级弹窗）。

use eframe::egui::{self, Align2, Color32, CornerRadius, Margin, Stroke};

use crate::state::actions::UiAction;
use crate::state::session::{
    LinkPathKind, QualityPreset, RemoteSessionState, SessionKeymapMode, ToolbarPopover,
    ViewportScaleMode,
};
use crate::state::tabs::TabId;

use super::palette::UiTheme;

/// 在远控视口上方居中叠加绘制悬浮工具栏与二级菜单。
pub fn render_session_toolbar(
    ctx: &egui::Context,
    session: &RemoteSessionState,
    is_favorite: bool,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
) {
    let sid = session.id;
    let y_offset = if session.fullscreen { 8.0 } else { 44.0 };

    let path_color = match session.telemetry.path {
        LinkPathKind::DirectP2p => theme.ok,
        LinkPathKind::Relay => theme.warn,
        LinkPathKind::Connecting => theme.text_muted,
    };

    let resp = egui::Area::new(egui::Id::new(("session_floating_toolbar", sid.0)))
        .anchor(Align2::CENTER_TOP, egui::vec2(0.0, y_offset))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            if !session.toolbar_expanded {
                let handle = egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(15, 23, 42, 235))
                    .stroke(Stroke::new(1.0_f32, theme.border))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(12, 3))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            ui.label(egui::RichText::new("●").size(9.0).color(path_color));
                            let label = format!(
                                "{} · {}ms ▾",
                                session.display_name, session.telemetry.rtt_ms
                            );
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new(label)
                                            .size(11.5)
                                            .color(Color32::from_rgb(226, 232, 240)),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text("展开会话工具栏")
                                .clicked()
                            {
                                actions.push(UiAction::SetToolbarExpanded(sid, true));
                            }
                        });
                    });
                if handle.response.hovered() {
                    actions.push(UiAction::ToolbarPointerEnter(sid));
                }
                return;
            }

            let bar = egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(15, 23, 42, 242))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(51, 65, 85)))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(Margin::symmetric(10, 5))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;

                        // 固定/自动收起
                        let pin_txt = if session.toolbar_pinned { "📌" } else { "📍" };
                        if ui
                            .small_button(pin_txt)
                            .on_hover_text(if session.toolbar_pinned {
                                "已固定（点击改为移开自动收起）"
                            } else {
                                "未固定（点击固定工具栏）"
                            })
                            .clicked()
                        {
                            actions.push(UiAction::ToggleToolbarPin(sid));
                        }

                        // 链路与分辨率遥测胶囊
                        ui.label(egui::RichText::new("●").size(9.0).color(path_color));
                        let path_str = match session.telemetry.path {
                            LinkPathKind::DirectP2p => "P2P",
                            LinkPathKind::Relay => "Relay",
                            LinkPathKind::Connecting => "连接中",
                        };
                        let pill = format!(
                            "{} {}ms | {}×{} | {:.1}M",
                            path_str,
                            session.telemetry.rtt_ms,
                            session.telemetry.encode_width,
                            session.telemetry.encode_height,
                            session.telemetry.bitrate_kbps as f32 / 1000.0
                        );
                        if ui
                            .selectable_label(
                                session.open_popover == Some(ToolbarPopover::Stats),
                                egui::RichText::new(pill).monospace().size(11.5),
                            )
                            .on_hover_text("查看端到端像素管道遥测")
                            .clicked()
                        {
                            actions.push(UiAction::ToggleToolbarPopover(sid, ToolbarPopover::Stats));
                        }

                        // 多显示器 1/2/3 快速切换
                        if session.telemetry.monitor_count > 1 {
                            for idx in 0..session.telemetry.monitor_count {
                                let active = session.telemetry.monitor_index == idx;
                                if ui
                                    .selectable_label(active, format!("{}", idx + 1))
                                    .on_hover_text(format!("切换到显示器 #{}", idx + 1))
                                    .clicked()
                                {
                                    actions.push(UiAction::SwitchSessionMonitor(sid, idx));
                                }
                            }
                        }

                        ui.separator();

                        // 显示 / 操作二级菜单
                        if ui
                            .selectable_label(
                                session.open_popover == Some(ToolbarPopover::Display),
                                "显示",
                            )
                            .clicked()
                        {
                            actions
                                .push(UiAction::ToggleToolbarPopover(sid, ToolbarPopover::Display));
                        }
                        if ui
                            .selectable_label(
                                session.open_popover == Some(ToolbarPopover::Actions),
                                "操作",
                            )
                            .clicked()
                        {
                            actions
                                .push(UiAction::ToggleToolbarPopover(sid, ToolbarPopover::Actions));
                        }

                        // 快捷开关
                        if ui
                            .selectable_label(session.view_only, if session.view_only { "仅看" } else { "操控" })
                            .on_hover_text("切换仅观看 / 键鼠操控模式")
                            .clicked()
                        {
                            actions.push(UiAction::ToggleSessionViewOnly(sid));
                        }
                        if ui
                            .selectable_label(session.muted, if session.muted { "静音" } else { "音频" })
                            .clicked()
                        {
                            actions.push(UiAction::ToggleSessionMute(sid));
                        }
                        let chat_label = if session.chat_unread > 0 {
                            format!("聊天({})", session.chat_unread)
                        } else {
                            "聊天".to_string()
                        };
                        if ui.selectable_label(session.chat_open, chat_label).clicked() {
                            actions.push(UiAction::ToggleSessionChat(sid));
                        }
                        let (star_txt, star_col, star_tip) = if is_favorite {
                            ("★", theme.warn, "已收藏到首页常用设备（点击取消收藏）")
                        } else {
                            ("☆", theme.text_muted, "收藏当前设备到首页常用列表")
                        };
                        if ui
                            .small_button(egui::RichText::new(star_txt).color(star_col))
                            .on_hover_text(star_tip)
                            .clicked()
                        {
                            actions.push(UiAction::ToggleSessionFavorite(sid));
                        }
                        if ui
                            .selectable_label(false, "文件")
                            .on_hover_text("打开该设备的文件传输标签页")
                            .clicked()
                        {
                            actions.push(UiAction::OpenFiles {
                                peer_id: session.peer_id.clone(),
                                display_name: session.display_name.clone(),
                            });
                        }
                        if ui
                            .selectable_label(session.hud_visible, "诊断")
                            .on_hover_text("开关右上角实时连接质量与权限排查 HUD")
                            .clicked()
                        {
                            actions.push(UiAction::ToggleSessionHud(sid));
                        }
                        if ui
                            .selectable_label(
                                session.fullscreen,
                                if session.fullscreen { "退出全屏" } else { "全屏" },
                            )
                            .on_hover_text("切换沉浸全屏 (Ctrl/Cmd+Shift+F)")
                            .clicked()
                        {
                            actions.push(UiAction::ToggleSessionFullscreen(sid));
                        }

                        ui.separator();

                        if ui.small_button("▴").on_hover_text("收起工具栏").clicked() {
                            actions.push(UiAction::SetToolbarExpanded(sid, false));
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("断开").color(Color32::WHITE).size(11.5),
                                )
                                .fill(theme.danger),
                            )
                            .clicked()
                        {
                            actions.push(UiAction::CloseTab(TabId::Remote(sid)));
                        }
                    });
                });

            let mut popover_hovered = false;
            if let Some(pop) = session.open_popover {
                ui.add_space(6.0);
                popover_hovered = render_popover(ui, session, pop, theme, actions);
            }

            if !bar.response.hovered()
                && !popover_hovered
                && !session.toolbar_pinned
                && session.open_popover.is_none()
            {
                actions.push(UiAction::ToolbarPointerLeave(sid));
            }
        });
    let _ = resp;
}

fn render_popover(
    ui: &mut egui::Ui,
    session: &RemoteSessionState,
    pop: ToolbarPopover,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
) -> bool {
    let sid = session.id;
    let frame = egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(15, 23, 42, 248))
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_width(260.0);
            match pop {
                ToolbarPopover::Stats => {
                    let t = &session.telemetry;
                    ui.label(egui::RichText::new("端到端像素管道遥测").strong());
                    ui.add_space(4.0);
                    ui.label(format!("物理采集：{} × {}", t.capture_width, t.capture_height));
                    ui.label(format!("实际编码：{} × {}", t.encode_width, t.encode_height));
                    ui.label(format!("实时帧率：{} fps · 码率 {} kbps", t.decoded_fps, t.bitrate_kbps));
                    ui.label(format!(
                        "解码耗时：{:.2} ms · 累计丢帧：{}",
                        t.decode_us as f32 / 1000.0,
                        t.dropped_frames
                    ));
                    ui.label(format!(
                        "色彩空间：{}",
                        if t.bt709_full { "BT.709 Full-Range" } else { "BT.601 Studio" }
                    ));
                    ui.label(format!("编码后端：{}", format_codec_backend(&t.encoder_backend)));
                    ui.label(format!("解码后端：{}", format_codec_backend(&t.decoder_backend)));
                    ui.label(format!(
                        "GPU 上传：局部 {} · 全量 {} · 静止跳过 {}",
                        t.partial_uploads, t.full_uploads, t.skipped_static_frames
                    ));
                }
                ToolbarPopover::Display => {
                    ui.label(egui::RichText::new("画质与视图模式").strong());
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        for preset in [QualityPreset::Crisp, QualityPreset::Balanced, QualityPreset::Smooth] {
                            if ui.selectable_label(session.quality == preset, preset.label_zh()).clicked() {
                                actions.push(UiAction::SetSessionQuality(sid, preset));
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.selectable_label(session.scale_mode == ViewportScaleMode::Adaptive, "自适应缩放").clicked() {
                            actions.push(UiAction::SetSessionScaleMode(sid, ViewportScaleMode::Adaptive));
                        }
                        if ui.selectable_label(session.scale_mode == ViewportScaleMode::Original, "1:1 原始像素").clicked() {
                            actions.push(UiAction::SetSessionScaleMode(sid, ViewportScaleMode::Original));
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("手动缩放：");
                        if ui.small_button("−").on_hover_text("缩小 25%").clicked() {
                            actions.push(UiAction::SetSessionZoomPct(sid, session.zoom_pct.saturating_sub(25).max(50)));
                        }
                        ui.label(egui::RichText::new(format!("{}%", session.zoom_pct)).monospace());
                        if ui.small_button("+").on_hover_text("放大 25%").clicked() {
                            actions.push(UiAction::SetSessionZoomPct(sid, (session.zoom_pct + 25).min(200)));
                        }
                        if ui.small_button("适应窗口").clicked() { actions.push(UiAction::ResetSessionViewport(sid)); }
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.selectable_label(session.match_host_display, "匹配被控分辨率").on_hover_text("按当前窗口比例动态匹配被控端显示器分辨率").clicked() {
                            actions.push(UiAction::ToggleSessionMatchHostDisplay(sid));
                        }
                        if ui.button("恢复原分辨率").on_hover_text("立即恢复被控端显示器原始分辨率并关闭虚拟屏").clicked() {
                            actions.push(UiAction::RestoreSessionHostDisplay(sid));
                        }
                    });
                    ui.add_space(4.0);
                    let host_supports_vdd = (session.telemetry.host_video_caps
                        & meshdesk_proto::VIDEO_CAP_VIRTUAL_DISPLAY_4K)
                        != 0;
                    ui.horizontal(|ui| {
                        let vdd_btn = ui.add_enabled(
                            host_supports_vdd,
                            egui::Button::new("4K 独占虚拟屏").selected(session.virtual_display_4k),
                        );
                        let tip = if host_supports_vdd {
                            "低分辨率物理屏按需启用 4K@60Hz 独占虚拟屏（断连或退出时自动恢复物理屏）"
                        } else {
                            "当前被控端未检测到可用 4K 虚拟屏能力（Windows 需通过安装程序勾选 MttVDD 驱动）"
                        };
                        if vdd_btn.on_hover_text(tip).on_disabled_hover_text(tip).clicked() {
                            actions.push(UiAction::ToggleSessionVirtualDisplay4k(sid));
                        }
                    });
                    ui.add_space(6.0);
                    let host_supports_444 = (session.telemetry.host_video_caps & meshdesk_proto::VIDEO_CAP_CHROMA_444) != 0;
                    ui.horizontal(|ui| {
                        ui.label("文字锐化：");
                        let tip = if host_supports_444 { "智能 4:4:4：运动走硬件 4:2:0，静止 300ms 自动无损补帧消除 4K 小字彩边" } else { "当前被控端版本暂不支持 4:4:4 全色度锐化" };
                        for mode in [meshdesk_proto::ChromaMode::AutoSmart, meshdesk_proto::ChromaMode::Always444, meshdesk_proto::ChromaMode::Standard420] {
                            let btn = ui.add_enabled(host_supports_444, egui::Button::new(mode.label_zh()).selected(session.chroma_mode == mode));
                            if btn.on_hover_text(tip).on_disabled_hover_text(tip).clicked() { actions.push(UiAction::SetSessionChromaMode(sid, mode)); }
                        }
                    });
                }
                ToolbarPopover::Actions => {
                    ui.label(egui::RichText::new("远端操作与输入").strong());
                    ui.add_space(4.0);
                    let km = match session.keymap_mode {
                        SessionKeymapMode::Smart => "键位映射：智能跨平台（点击切换）",
                        SessionKeymapMode::Raw => "键位映射：原始物理键码（点击切换）",
                    };
                    if ui.button(km).clicked() { actions.push(UiAction::ToggleSessionKeymap(sid)); }
                    let clip = if session.clipboard_sync { "剪贴板同步：已开启" } else { "剪贴板同步：已关闭" };
                    if ui.button(clip).clicked() { actions.push(UiAction::ToggleSessionClipboard(sid)); }
                    if ui.button("强制刷新高清关键帧 (IDR)").clicked() { actions.push(UiAction::RequestSessionKeyframe(sid)); }
                    if ui.button("重新连接当前会话").clicked() { actions.push(UiAction::ReconnectSession(sid)); }
                    if ui.button("发送 WakeHost 唤醒被控端").clicked() { actions.push(UiAction::WakeSessionHost(sid)); }
                    if ui.button("发送 Ctrl+Alt+Del (SAS)").on_hover_text("唤起 Windows 锁屏/登录安全注意界面（需 Windows 被控端以系统服务运行）").clicked() {
                        actions.push(UiAction::SendSessionSas(sid));
                    }
                }
            }
        });
    frame.response.hovered()
}

fn format_codec_backend(raw: &str) -> &str {
    match raw {
        "macos-videotoolbox" => "VideoToolbox 硬件",
        "windows-media-foundation" => "Media Foundation 硬件",
        "openh264-sw" => "OpenH264 软件",
        "" => "等待握手 / 旧版被控端",
        other => other,
    }
}
