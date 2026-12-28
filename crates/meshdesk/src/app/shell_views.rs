//! `MeshDeskShell` 的首页、设置页与全局底部通知条视图绑定（从 `shell.rs` 拆分以保持单模块 ≤ 400 行）。

use eframe::egui;

use crate::console_tasks::{ProbeOutcome, RelayProbeState};
use crate::state::actions::UiAction;
use crate::ui::home_devices::{
    DeviceCardItem, HomeDeviceCommand, PeerProbeView, render_home_devices,
};
use crate::ui::home_identity::{HomeIdentityView, render_home_identity};
use crate::ui::palette::UiTheme;
use crate::ui::settings_view::{
    AutostartView, RelayProbeUiKind, RelayProbeView, SettingsCommand, SettingsViewContext,
    render_settings_view,
};

use super::shell::MeshDeskShell;

impl MeshDeskShell {
    pub(super) fn render_notice_bar(
        &self,
        ctx: &egui::Context,
        theme: UiTheme,
        actions: &mut Vec<UiAction>,
    ) {
        let Some(notice) = &self.workspace.home.notice else {
            return;
        };
        let accent = if notice.is_error {
            theme.danger
        } else {
            theme.ok
        };
        egui::TopBottomPanel::bottom("meshdesk_notice_bar")
            .frame(
                egui::Frame::new()
                    .fill(theme.bg_panel)
                    .stroke(egui::Stroke::new(1.0_f32, accent.gamma_multiply(0.55)))
                    .inner_margin(egui::Margin::symmetric(12, 6)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&notice.message)
                            .size(12.5)
                            .color(accent),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("×").clicked() {
                            actions.push(UiAction::DismissNotice);
                        }
                    });
                });
            });
    }

    pub(super) fn render_settings_tab(
        &mut self,
        ui: &mut egui::Ui,
        theme: UiTheme,
        actions: &mut Vec<UiAction>,
        settings_cmds: &mut Vec<SettingsCommand>,
    ) {
        let dirty = self.console.dirty();
        let active_relay = self.console.active_relay_url().map(|u| u.to_string());
        let active_ca = self
            .console
            .active_relay_ca_cert()
            .map(|p| p.display().to_string());
        let allow_peers = self.console.allow_peers().to_vec();
        let relay_probe = match self.tasks.relay_probe() {
            RelayProbeState::Idle => RelayProbeView {
                kind: RelayProbeUiKind::Idle,
                tested_url: "",
                detail: "",
            },
            RelayProbeState::Probing { url } => RelayProbeView {
                kind: RelayProbeUiKind::Probing,
                tested_url: url,
                detail: "",
            },
            RelayProbeState::Ok {
                url,
                latency_ms,
                detail,
            } => RelayProbeView {
                kind: RelayProbeUiKind::Ok(*latency_ms),
                tested_url: url,
                detail,
            },
            RelayProbeState::Err { url, detail } => RelayProbeView {
                kind: RelayProbeUiKind::Err,
                tested_url: url,
                detail,
            },
        };
        let auto = self.tasks.autostart();
        let mut sctx = SettingsViewContext {
            allow_peers: &allow_peers,
            allow_peer_input: &mut self.allow_peer_input,
            ca_pem_input: &mut self.ca_pem_input,
            relay_probe,
            autostart: AutostartView {
                supported: auto.supported,
                installed: auto.installed,
                running: auto.running,
                busy: self.tasks.autostart_busy(),
                state: &auto.state,
                detail: &auto.detail,
            },
            active_relay_url: active_relay.as_deref(),
            active_relay_ca_cert: active_ca.as_deref(),
        };
        let _ = render_settings_view(
            ui,
            self.workspace.home.settings_section,
            &mut self.console.draft,
            dirty,
            &mut sctx,
            theme,
            actions,
            settings_cmds,
        );
    }

    pub(super) fn render_home_tab(
        &mut self,
        ui: &mut egui::Ui,
        theme: UiTheme,
        actions: &mut Vec<UiAction>,
        home_cmds: &mut Vec<HomeDeviceCommand>,
    ) {
        let mut target = self.console.draft.quick_target.clone();
        {
            let d = &self.console.draft;
            let relay = (!d.relay_url_str.trim().is_empty()).then_some(d.relay_url_str.as_str());
            let id_view = HomeIdentityView {
                local_peer_id: &self.local_peer_id,
                local_ticket: &self.local_ticket,
                host_enabled: d.host_enabled,
                access_token: if !d.host_access_token.is_empty() {
                    &d.host_access_token
                } else {
                    &d.access_token_str
                },
                reveal_token: self.workspace.home.reveal_access_token,
                allowlist_count: self.console.allow_peers().len(),
                relay_url: relay,
                allow_input: d.host_allow_input,
                allow_audio: d.host_audio,
                allow_file_transfer: d.host_file_transfer,
                allow_clipboard: d.host_clipboard,
            };
            let cards: Vec<DeviceCardItem<'_>> = self
                .console
                .devices()
                .iter()
                .enumerate()
                .map(|(index, dev)| DeviceCardItem {
                    index,
                    name: &dev.name,
                    peer_id: &dev.peer_id,
                    group: &dev.group,
                    note: &dev.note,
                    pinned: dev.pinned,
                })
                .collect();
            let probe = match self.tasks.probe() {
                ProbeOutcome::Idle => PeerProbeView::Idle,
                ProbeOutcome::Loading(msg) => PeerProbeView::Loading(msg),
                ProbeOutcome::PingOk {
                    path_kind,
                    path_detail,
                    rtt_ms,
                    ..
                } => PeerProbeView::Ok {
                    path_kind,
                    path_detail,
                    rtt_ms: *rtt_ms,
                },
                ProbeOutcome::Err(msg) => PeerProbeView::Err(msg),
            };

            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(300.0);
                    render_home_identity(ui, &id_view, theme, actions);
                });
                ui.separator();
                let _ = render_home_devices(
                    ui,
                    &mut target,
                    &self.workspace.home,
                    probe,
                    &cards,
                    theme,
                    actions,
                    home_cmds,
                );
            });
        }
        if target != self.console.draft.quick_target {
            self.console.draft.quick_target = target;
        }
    }
}
