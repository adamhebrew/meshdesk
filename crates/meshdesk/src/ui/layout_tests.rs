//! 无头 `egui::Context` 布局几何回归测试：
//! 断言测速按钮在最小窗口（920×620）与默认窗口（1240×800）下均不溢出父容器边框、互不重叠，
//! 且设置页全部分组均常驻可见底部保存按钮与中继测试入口。

use eframe::egui;

use crate::console_state::ConfigDraft;
use crate::state::home::{HomeUiState, SettingsSection};

use super::home_devices::{HomeDevicesLayoutMetrics, PeerProbeView, render_home_devices};
use super::home_identity::{HomeIdentityView, render_home_identity};
use super::palette::UiTheme;
use super::settings_view::{
    AutostartView, RelayProbeUiKind, RelayProbeView, SettingsLayoutMetrics, SettingsViewContext,
    render_settings_view,
};

fn run_headless_frame<R>(width: f32, height: f32, mut f: impl FnMut(&mut egui::Ui) -> R) -> R {
    let ctx = egui::Context::default();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(width, height),
        )),
        ..Default::default()
    };
    let mut result = None;
    let _ = ctx.run(input, |ctx| {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().inner_margin(egui::Margin::same(12)))
            .show(ctx, |ui| {
                result = Some(f(ui));
            });
    });
    result.expect("headless egui frame must execute closure")
}

#[test]
fn home_connect_bar_speed_button_never_overflows_or_overlaps() {
    let theme = UiTheme::for_dark(true);
    let home = HomeUiState::default();

    for (win_w, win_h) in [(920.0_f32, 620.0_f32), (1240.0, 800.0)] {
        let mut target = String::new();
        let mut actions = Vec::new();
        let mut cmds = Vec::new();

        let metrics: HomeDevicesLayoutMetrics = run_headless_frame(win_w, win_h, |ui| {
            let mut m = HomeDevicesLayoutMetrics::default();
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(300.0);
                    let id_view = HomeIdentityView {
                        local_peer_id: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                        local_ticket: "ticket-sample",
                        host_enabled: true,
                        host_unattended_access: true,
                        access_token: "ABCD-EFGH-IJKL-MNOP-QRST-UVWX",
                        reveal_token: true,
                        allowlist_count: 1,
                        relay_url: Some("https://sync.example.com"),
                        allow_input: true,
                        allow_audio: true,
                        allow_file_transfer: true,
                        allow_clipboard: true,
                    };
                    render_home_identity(ui, &id_view, theme, &mut actions);
                });
                ui.separator();
                m = render_home_devices(
                    ui,
                    &mut target,
                    &home,
                    PeerProbeView::Ok {
                        path_kind: "DIRECT",
                        path_detail: "192.168.1.20:41234",
                        rtt_ms: 14.2,
                    },
                    &[],
                    theme,
                    &mut actions,
                    &mut cmds,
                );
            });
            m
        });

        let container = metrics.container_rect.expect("container rect recorded");
        assert_eq!(
            metrics.connect_bar_buttons.len(),
            4,
            "connection bar must render all 4 buttons"
        );
        // 断言每个按钮都在窗口右边界（扣除 12px margin）与父容器右边界之内
        let max_allowed_x = (win_w - 12.0).min(container.max.x) + 1.0;
        for (i, rect) in metrics.connect_bar_buttons.iter().enumerate() {
            assert!(
                rect.max.x <= max_allowed_x,
                "win {win_w}x{win_h}: button #{i} right edge ({}) exceeds limit ({max_allowed_x})",
                rect.max.x
            );
        }
        // 断言 4 个按钮两两互不重叠
        for i in 0..metrics.connect_bar_buttons.len() {
            for j in (i + 1)..metrics.connect_bar_buttons.len() {
                assert!(
                    !metrics.connect_bar_buttons[i].intersects(metrics.connect_bar_buttons[j]),
                    "win {win_w}x{win_h}: button #{i} overlaps button #{j}"
                );
            }
        }
    }
}

#[test]
fn settings_view_always_renders_save_button_inside_min_viewport_and_relay_probe_in_network() {
    let theme = UiTheme::for_dark(true);
    let sections = [
        SettingsSection::General,
        SettingsSection::Security,
        SettingsSection::Network,
        SettingsSection::Display,
        SettingsSection::Storage,
    ];

    for section in sections {
        let mut draft = ConfigDraft::default();
        let mut allow_input = String::new();
        let mut ca_pem_input = String::new();
        let mut actions = Vec::new();
        let mut cmds = Vec::new();

        let metrics: SettingsLayoutMetrics = run_headless_frame(920.0, 620.0, |ui| {
            let mut sctx = SettingsViewContext {
                allow_peers: &[],
                allow_peer_input: &mut allow_input,
                ca_pem_input: &mut ca_pem_input,
                relay_probe: RelayProbeView {
                    kind: RelayProbeUiKind::Idle,
                    tested_url: "",
                    detail: "",
                },
                autostart: AutostartView {
                    supported: true,
                    installed: false,
                    running: false,
                    busy: false,
                    state: "未安装",
                    detail: "",
                },
                active_relay_url: None,
                active_relay_ca_cert: None,
            };
            render_settings_view(
                ui,
                section,
                &mut draft,
                true,
                &mut sctx,
                theme,
                &mut actions,
                &mut cmds,
            )
        });

        let save_rect = metrics
            .save_button_rect
            .expect("save button must always be rendered");
        assert!(
            save_rect.max.x <= 920.0 - 11.0 && save_rect.max.y <= 620.0 - 11.0,
            "section {section:?}: save button rect {save_rect:?} overflows 920x620 viewport"
        );
        if section == SettingsSection::Network {
            let test_rect = metrics
                .test_relay_button_rect
                .expect("network section must render relay probe button");
            assert!(
                test_rect.max.x <= 920.0 - 11.0,
                "test relay button rect {test_rect:?} overflows 920px viewport"
            );
        }
    }
}
