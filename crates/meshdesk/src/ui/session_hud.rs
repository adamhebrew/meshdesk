//! 远控会话实时连接质量、自动重连倒计时与权限排障诊断 HUD（纯视图层，零网络/运行时依赖）。

use eframe::egui::{self, Align2, Color32, CornerRadius, Margin, Stroke};
use meshdesk_proto::{
    VIDEO_CAP_CHROMA_444, VIDEO_CAP_CLIPBOARD_IMAGE, VIDEO_CAP_VIRTUAL_DISPLAY_4K,
};

use crate::state::actions::UiAction;
use crate::state::session::{LinkPathKind, RemoteSessionState, SessionTelemetry};

use super::palette::UiTheme;

/// 实时链路质量分级（供 HUD 徽章与告警胶囊统一判定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkQualityGrade {
    Good,
    Fair,
    Poor,
    Reconnecting,
}

impl LinkQualityGrade {
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Good => "连接极佳",
            Self::Fair => "链路一般",
            Self::Poor => "弱网告警",
            Self::Reconnecting => "正在重连",
        }
    }

    pub fn color(self, theme: UiTheme) -> Color32 {
        match self {
            Self::Good => theme.ok,
            Self::Fair => theme.warn,
            Self::Poor | Self::Reconnecting => theme.danger,
        }
    }
}

/// 诊断提示严重级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintSeverity {
    Info,
    Warn,
    Error,
}

/// 单条可执行排障建议。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiagnosticHint {
    pub title: &'static str,
    pub detail: &'static str,
    pub severity: HintSeverity,
}

/// 判断当前 `status_banner` 是否处于断线重连/恢复状态。
pub fn is_reconnecting_banner(status_banner: &str) -> bool {
    status_banner.contains("自动重连")
        || status_banner.contains("重新建立")
        || status_banner.contains("连接断开")
        || status_banner.contains("重试")
}

/// 判断当前 `status_banner` 是否提示操作系统权限/采集受阻。
pub fn is_permission_banner(status_banner: &str) -> bool {
    let lower = status_banner.to_ascii_lowercase();
    status_banner.contains("权限")
        || status_banner.contains("录屏")
        || status_banner.contains("辅助功能")
        || status_banner.contains("采集失败")
        || status_banner.contains("黑屏")
        || lower.contains("screen recording")
        || lower.contains("accessibility")
        || lower.contains("tcc")
        || lower.contains("access denied")
}

/// 基于实时遥测与状态文案计算链路质量等级。
pub fn evaluate_link_quality(
    telemetry: &SessionTelemetry,
    status_banner: &str,
) -> LinkQualityGrade {
    if is_reconnecting_banner(status_banner) || telemetry.path == LinkPathKind::Connecting {
        return LinkQualityGrade::Reconnecting;
    }
    if telemetry.rtt_ms >= 150
        || telemetry.dropped_frames >= 20
        || (telemetry.decoded_fps > 0 && telemetry.decoded_fps < 12)
    {
        return LinkQualityGrade::Poor;
    }
    if telemetry.path == LinkPathKind::Relay
        || telemetry.rtt_ms >= 60
        || telemetry.dropped_frames >= 3
    {
        return LinkQualityGrade::Fair;
    }
    LinkQualityGrade::Good
}

/// 汇总当前会话所有命中的实时诊断建议（按严重程度从高到低排列）。
pub fn collect_diagnostic_hints(session: &RemoteSessionState) -> Vec<DiagnosticHint> {
    let mut hints = Vec::new();
    let t = &session.telemetry;

    if is_reconnecting_banner(&session.status_banner) {
        hints.push(DiagnosticHint {
            title: "链路中断，正在自动退避重连",
            detail: "画布已保留最后一帧，点击「立即重连」可跳过倒计时。",
            severity: HintSeverity::Error,
        });
    }
    if is_permission_banner(&session.status_banner) {
        hints.push(DiagnosticHint {
            title: "被控端系统权限或采集受阻",
            detail: "macOS 请在「系统设置 → 隐私与安全性」勾选屏幕录制与辅助功能；Windows 请以管理员或系统服务运行。",
            severity: HintSeverity::Error,
        });
    }
    if t.rtt_ms >= 150 {
        hints.push(DiagnosticHint {
            title: "弱网高延迟 (RTT ≥ 150ms)",
            detail: "建议在顶部「显示」切至「流畅省流」或标准 4:2:0 降低码率抖动。",
            severity: HintSeverity::Warn,
        });
    }
    if t.path == LinkPathKind::Relay {
        hints.push(DiagnosticHint {
            title: "当前经由 Relay 中继转发",
            detail: "双方可能处于对称 NAT 或 UDP 受限网络；局域网场景可放行 UDP 端口以自动升级 P2P。",
            severity: HintSeverity::Warn,
        });
    }
    if t.encoder_backend == "openh264-sw" {
        hints.push(DiagnosticHint {
            title: "被控端已回退 OpenH264 软件编码",
            detail: "硬件编码器不可用或初始化失败，4K 分辨率下 CPU 占用偏高，可切换「均衡高清」。",
            severity: HintSeverity::Info,
        });
    }
    hints
}

/// 渲染远控会话实时诊断叠加层：
/// 1. 断线重连 / 权限受阻 / 弱网时自动浮出紧凑告警条（不遮挡主操作区，支持一键立即重连）；
/// 2. 当 `session.hud_visible == true` 时在右上角渲染完整实时诊断 HUD 卡片。
pub fn render_session_hud(
    ctx: &egui::Context,
    session: &RemoteSessionState,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
) {
    let sid = session.id;
    let grade = evaluate_link_quality(&session.telemetry, &session.status_banner);
    let reconnecting = is_reconnecting_banner(&session.status_banner);
    let perm_issue = is_permission_banner(&session.status_banner);

    // 1. 断线重连或权限告警自动浮出条（仅在未锁屏且有帧时显示，避免与锁屏/无帧卡片重叠）
    if !session.host_locked && (reconnecting || perm_issue) {
        let bottom_offset = if session.view_only { -48.0 } else { -14.0 };
        egui::Area::new(egui::Id::new(("session_reconnect_banner", sid.0)))
            .anchor(Align2::LEFT_BOTTOM, egui::vec2(14.0, bottom_offset))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(15, 23, 42, 238))
                    .stroke(Stroke::new(1.0_f32, theme.danger.gamma_multiply(0.85)))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(12, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(egui::RichText::new("●").size(9.0).color(theme.danger));
                            ui.label(
                                egui::RichText::new(&session.status_banner)
                                    .size(12.0)
                                    .color(Color32::from_rgb(248, 250, 252)),
                            );
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("立即重连")
                                            .size(11.5)
                                            .color(Color32::WHITE),
                                    )
                                    .fill(theme.accent),
                                )
                                .clicked()
                            {
                                actions.push(UiAction::ReconnectSession(sid));
                            }
                            if !session.hud_visible
                                && ui
                                    .small_button("诊断")
                                    .on_hover_text("展开实时连接质量与权限排查面板")
                                    .clicked()
                            {
                                actions.push(UiAction::ToggleSessionHud(sid));
                            }
                        });
                    });
            });
    }

    if !session.hud_visible {
        return;
    }

    // 2. 右上角可切换实时诊断 HUD 卡片
    let y_top = if session.fullscreen { 48.0 } else { 84.0 };
    egui::Area::new(egui::Id::new(("session_diagnostics_hud", sid.0)))
        .anchor(Align2::RIGHT_TOP, egui::vec2(-14.0, y_top))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(15, 23, 42, 238))
                .stroke(Stroke::new(1.0_f32, theme.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(296.0);
                    render_hud_contents(ui, session, grade, theme, actions);
                });
        });
}

fn render_hud_contents(
    ui: &mut egui::Ui,
    session: &RemoteSessionState,
    grade: LinkQualityGrade,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
) {
    let sid = session.id;
    let t = &session.telemetry;
    let text_light = Color32::from_rgb(226, 232, 240);

    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("●").size(10.0).color(grade.color(theme)));
        ui.label(
            egui::RichText::new(format!("实时诊断 · {}", grade.label_zh()))
                .strong()
                .size(13.0)
                .color(text_light),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("×").on_hover_text("关闭诊断 HUD").clicked() {
                actions.push(UiAction::ToggleSessionHud(sid));
            }
        });
    });
    ui.separator();

    let path_label = match t.path {
        LinkPathKind::DirectP2p => "Direct P2P 直连",
        LinkPathKind::Relay => "Relay 中继转发",
        LinkPathKind::Connecting => "正在握手/重连",
    };
    egui::Grid::new(("hud_metrics_grid", sid.0))
        .num_columns(2)
        .spacing([12.0, 4.0])
        .show(ui, |ui| {
            metric_row(ui, "链路路径", &format!("{path_label} · {} ms", t.rtt_ms), theme, text_light);
            metric_row(
                ui,
                "帧率 / 解码",
                &format!("{} fps · {:.1} ms", t.decoded_fps, t.decode_us as f32 / 1000.0),
                theme,
                text_light,
            );
            metric_row(
                ui,
                "码率 / 丢帧",
                &format!("{} kbps · 丢 {} 帧", t.bitrate_kbps, t.dropped_frames),
                theme,
                text_light,
            );
            metric_row(
                ui,
                "分辨率管线",
                &format!(
                    "{}×{} → {}×{}",
                    t.capture_width, t.capture_height, t.encode_width, t.encode_height
                ),
                theme,
                text_light,
            );
            metric_row(
                ui,
                "编码 / 解码",
                &format!("{} / {}", short_backend(&t.encoder_backend), short_backend(&t.decoder_backend)),
                theme,
                text_light,
            );
        });

    ui.add_space(6.0);
    let caps = t.host_video_caps;
    let cap_tags = [
        ("4:4:4锐化", (caps & VIDEO_CAP_CHROMA_444) != 0),
        ("图剪贴板", (caps & VIDEO_CAP_CLIPBOARD_IMAGE) != 0),
        ("4K虚拟屏", (caps & VIDEO_CAP_VIRTUAL_DISPLAY_4K) != 0),
    ];
    ui.horizontal_wrapped(|ui| {
        for (name, enabled) in cap_tags {
            let color = if enabled { theme.ok } else { theme.text_muted };
            let prefix = if enabled { "✓" } else { "–" };
            ui.label(egui::RichText::new(format!("{prefix}{name}")).size(11.0).color(color));
        }
    });

    let hints = collect_diagnostic_hints(session);
    if !hints.is_empty() {
        ui.separator();
        for h in hints {
            let col = match h.severity {
                HintSeverity::Error => theme.danger,
                HintSeverity::Warn => theme.warn,
                HintSeverity::Info => theme.accent,
            };
            ui.label(egui::RichText::new(h.title).size(11.5).strong().color(col));
            ui.label(egui::RichText::new(h.detail).size(11.0).color(theme.text_muted));
            ui.add_space(3.0);
        }
    }

    ui.separator();
    ui.label(
        egui::RichText::new("权限自检：macOS 需勾选「屏幕录制 + 辅助功能」；Windows 遇 UAC 弹框请以系统服务运行被控端。")
            .size(10.5)
            .color(theme.text_muted),
    );
}

fn metric_row(ui: &mut egui::Ui, label: &str, value: &str, theme: UiTheme, value_color: Color32) {
    ui.label(egui::RichText::new(label).size(11.5).color(theme.text_muted));
    ui.label(egui::RichText::new(value).monospace().size(11.5).color(value_color));
    ui.end_row();
}

fn short_backend(raw: &str) -> &str {
    match raw {
        "macos-videotoolbox" => "VT 硬件",
        "windows-media-foundation" => "MF 硬件",
        "openh264-sw" => "OpenH264 软",
        "" => "等待",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::session::SessionId;

    fn sample_session() -> RemoteSessionState {
        let mut s = RemoteSessionState::new(
            SessionId(1),
            "peer-test".to_string(),
            "测试主机".to_string(),
            false,
        );
        s.telemetry.path = LinkPathKind::DirectP2p;
        s.telemetry.rtt_ms = 18;
        s.telemetry.decoded_fps = 60;
        s.status_banner = "已连接".to_string();
        s
    }

    #[test]
    fn evaluate_link_quality_classifies_good_fair_poor_and_reconnecting() {
        let mut s = sample_session();
        assert_eq!(
            evaluate_link_quality(&s.telemetry, &s.status_banner),
            LinkQualityGrade::Good
        );

        s.telemetry.path = LinkPathKind::Relay;
        assert_eq!(
            evaluate_link_quality(&s.telemetry, &s.status_banner),
            LinkQualityGrade::Fair
        );

        s.telemetry.rtt_ms = 165;
        assert_eq!(
            evaluate_link_quality(&s.telemetry, &s.status_banner),
            LinkQualityGrade::Poor
        );

        s.status_banner = "连接中断，2 秒后自动重连（第 1/5 次）...".to_string();
        assert_eq!(
            evaluate_link_quality(&s.telemetry, &s.status_banner),
            LinkQualityGrade::Reconnecting
        );
    }

    #[test]
    fn collect_diagnostic_hints_surfaces_reconnect_permission_relay_and_sw_encoder() {
        let mut s = sample_session();
        assert!(collect_diagnostic_hints(&s).is_empty());

        s.telemetry.path = LinkPathKind::Relay;
        s.telemetry.rtt_ms = 180;
        s.telemetry.encoder_backend = "openh264-sw".to_string();
        s.status_banner = "屏幕录制权限未授予，2 秒后自动重连（第 1/5 次）...".to_string();

        let hints = collect_diagnostic_hints(&s);
        assert_eq!(hints.len(), 5);
        assert_eq!(hints[0].severity, HintSeverity::Error);
        assert_eq!(hints[1].severity, HintSeverity::Error);
        assert_eq!(hints[2].severity, HintSeverity::Warn);
        assert_eq!(hints[3].severity, HintSeverity::Warn);
        assert_eq!(hints[4].severity, HintSeverity::Info);
    }
}
