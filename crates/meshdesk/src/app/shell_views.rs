//! `MeshDeskShell` 的首页、设置页、全局快捷键与悬浮 Toast 通知视图绑定（从 `shell.rs` 拆分以保持单模块 ≤ 400 行）。

use std::time::{Duration, Instant};

use eframe::egui;

use crate::console_tasks::{ProbeOutcome, RelayProbeState};
use crate::state::actions::UiAction;
use crate::state::home::SettingsSection;
use crate::state::session::SessionId;
use crate::state::tabs::TabId;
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

const INFO_TOAST_TTL: Duration = Duration::from_millis(3500);
const ERROR_TOAST_TTL: Duration = Duration::from_millis(7000);

impl MeshDeskShell {
    /// 记录已连接远端节点到最近设备列表（按规范 EndpointId 去重）。
    pub(super) fn record_connected_peer(&mut self, raw_target: &str, canonical_id: Option<&str>) {
        let key = canonical_id.unwrap_or(raw_target);
        let fallback_name = if raw_target.trim() != key { raw_target.trim() } else { "" };
        self.console.touch_or_record_connected_device(key, fallback_name);
    }

    /// 在活跃远控会话中一键切换收藏状态并实时同步首页与持久化配置。
    pub(super) fn handle_toggle_device_favorite(&mut self, peer_id: &str, display_name: &str) {
        match self.console.toggle_favorite_for_peer(peer_id, display_name) {
            Ok((pinned, _)) => {
                let label = if display_name.trim().is_empty() { peer_id } else { display_name.trim() };
                let message = if pinned {
                    format!("已收藏设备「{label}」到首页常用列表")
                } else {
                    format!("已取消收藏设备「{label}」")
                };
                let _ = self.workspace.apply(UiAction::SetNotice { message, is_error: false });
            }
            Err(err) => {
                let _ = self.workspace.apply(UiAction::SetNotice {
                    message: format!("收藏操作失败：{err}"),
                    is_error: true,
                });
            }
        }
    }

    /// 动态视口同步：按当前远控区域逻辑尺寸与 DPI 防抖下发 `SetViewport`，不触发无条件重绘。
    pub(super) fn sync_active_remote_viewport(&mut self, ctx: &egui::Context, avail: egui::Vec2, sid: SessionId) {
        let Some(sess) = self.workspace.remotes.get(&sid) else { return; };
        let lw = avail.x.round().clamp(0.0, u16::MAX as f32) as u16;
        let lh = avail.y.round().clamp(0.0, u16::MAX as f32) as u16;
        let scale_x100 = (ctx.pixels_per_point() * 100.0).round().clamp(50.0, 500.0) as u16;
        if let Some(wait) = self.sessions.sync_viewport(
            sid, lw, lh, scale_x100, sess.quality, sess.scale_mode, sess.match_host_display,
        ) {
            ctx.request_repaint_after(wait);
        }
    }

    /// 同步通知变更时间戳，确保每次新通知都能按 TTL 自动消隐。
    pub(super) fn sync_notice_timer(&mut self) {
        let cur = self
            .workspace
            .home
            .notice
            .as_ref()
            .map(|n| (n.message.clone(), n.is_error));
        if cur != self.last_notice_key {
            self.notice_shown_at = cur.as_ref().map(|_| Instant::now());
            self.last_notice_key = cur;
        }
    }

    /// 全局键盘快捷键与分层 `Escape` 优先级处理：
    /// - 远控视口正在转发键盘时，不截获 `Escape` 和常用组合键（除显式 `Ctrl/Cmd+Shift+F` 与已打开的本地弹窗/聊天抽屉）。
    /// - 非远控输入场景支持 `Ctrl/Cmd+1..9`、`Ctrl/Cmd+W`、`Ctrl/Cmd+T`、`Ctrl/Cmd+,`、`Ctrl/Cmd+S`。
    pub(super) fn handle_global_shortcuts(
        &self,
        ctx: &egui::Context,
        actions: &mut Vec<UiAction>,
        settings_cmds: &mut Vec<SettingsCommand>,
    ) {
        let active = self.workspace.tabs.active();
        let active_remote = match active {
            TabId::Remote(sid) => self.workspace.remotes.get(&sid).map(|s| (sid, s)),
            _ => None,
        };
        let remote_capturing_kb = active_remote.is_some_and(|(sid, sess)| {
            sess.can_forward_input()
                && self
                    .presenters
                    .get(&sid)
                    .is_some_and(|p| p.texture_id().is_some())
        });

        let (esc, cmd_shift_f, cmd_only_key) = ctx.input(|i| {
            let m = i.modifiers;
            let esc = i.key_pressed(egui::Key::Escape);
            let csf = m.command && m.shift && !m.alt && i.key_pressed(egui::Key::F);
            let cmd_key = if m.command && !m.shift && !m.alt {
                [
                    egui::Key::S,
                    egui::Key::Comma,
                    egui::Key::W,
                    egui::Key::T,
                    egui::Key::Num1,
                    egui::Key::Num2,
                    egui::Key::Num3,
                    egui::Key::Num4,
                    egui::Key::Num5,
                    egui::Key::Num6,
                    egui::Key::Num7,
                    egui::Key::Num8,
                    egui::Key::Num9,
                ]
                .into_iter()
                .find(|&k| i.key_pressed(k))
            } else {
                None
            };
            (esc, csf, cmd_key)
        });

        if cmd_shift_f && let Some((sid, _)) = active_remote {
            actions.push(UiAction::ToggleSessionFullscreen(sid));
        }

        if esc {
            if let Some((sid, sess)) = active_remote {
                if sess.open_popover.is_some() {
                    actions.push(UiAction::CloseToolbarPopover(sid));
                } else if sess.chat_open {
                    actions.push(UiAction::ToggleSessionChat(sid));
                } else if !remote_capturing_kb && sess.fullscreen {
                    actions.push(UiAction::ExitFullscreenIfActive);
                }
            } else if self.workspace.is_immersive_fullscreen() {
                actions.push(UiAction::ExitFullscreenIfActive);
            }
        }

        if remote_capturing_kb || ctx.wants_keyboard_input() {
            return;
        }

        let Some(key) = cmd_only_key else {
            return;
        };
        match key {
            egui::Key::S if active == TabId::Settings && self.console.dirty() => {
                settings_cmds.push(SettingsCommand::Save);
            }
            egui::Key::Comma => {
                actions.push(UiAction::OpenSettings(SettingsSection::General));
            }
            egui::Key::W => {
                let closable = self
                    .workspace
                    .tabs
                    .tabs()
                    .iter()
                    .any(|t| t.id == active && t.closable);
                if closable {
                    actions.push(UiAction::CloseTab(active));
                }
            }
            egui::Key::T => {
                actions.push(UiAction::ActivateTab(TabId::Home));
            }
            egui::Key::Num1
            | egui::Key::Num2
            | egui::Key::Num3
            | egui::Key::Num4
            | egui::Key::Num5
            | egui::Key::Num6
            | egui::Key::Num7
            | egui::Key::Num8
            | egui::Key::Num9 => {
                let idx = match key {
                    egui::Key::Num1 => 0,
                    egui::Key::Num2 => 1,
                    egui::Key::Num3 => 2,
                    egui::Key::Num4 => 3,
                    egui::Key::Num5 => 4,
                    egui::Key::Num6 => 5,
                    egui::Key::Num7 => 6,
                    egui::Key::Num8 => 7,
                    _ => 8,
                };
                if let Some(tab) = self.workspace.tabs.tabs().get(idx) {
                    actions.push(UiAction::ActivateTab(tab.id));
                }
            }
            _ => {}
        }
    }

    /// 右下角无布局抖动悬浮 Toast 通知（普通 3.5s / 错误 7.0s 自动消隐，悬停暂停计时）。
    pub(super) fn render_notice_toast(
        &mut self,
        ctx: &egui::Context,
        theme: UiTheme,
        actions: &mut Vec<UiAction>,
    ) {
        self.sync_notice_timer();
        let Some(notice) = self.workspace.home.notice.clone() else {
            return;
        };
        let ttl = if notice.is_error {
            ERROR_TOAST_TTL
        } else {
            INFO_TOAST_TTL
        };
        let shown_at = *self.notice_shown_at.get_or_insert_with(Instant::now);
        let elapsed = shown_at.elapsed();
        if elapsed >= ttl {
            actions.push(UiAction::DismissNotice);
            return;
        }

        let accent = if notice.is_error {
            theme.danger
        } else {
            theme.ok
        };
        let toast = egui::Area::new(egui::Id::new("meshdesk_notice_toast"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -16.0))
            .order(egui::Order::Tooltip)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(theme.bg_panel)
                    .stroke(egui::Stroke::new(1.0_f32, accent.gamma_multiply(0.65)))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_max_width(420.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("●").size(9.0).color(accent));
                            ui.label(
                                egui::RichText::new(&notice.message)
                                    .size(12.5)
                                    .color(theme.text_primary),
                            );
                            if ui.small_button("×").on_hover_text("关闭通知").clicked() {
                                actions.push(UiAction::DismissNotice);
                            }
                        });
                    })
            });

        if toast.response.hovered() {
            self.notice_shown_at = Some(Instant::now());
        } else {
            ctx.request_repaint_after(ttl.saturating_sub(elapsed));
        }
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
            RelayProbeState::Idle => RelayProbeView { kind: RelayProbeUiKind::Idle, tested_url: "", detail: "" },
            RelayProbeState::Probing { url } => RelayProbeView { kind: RelayProbeUiKind::Probing, tested_url: url, detail: "" },
            RelayProbeState::Ok { url, latency_ms, detail } => RelayProbeView { kind: RelayProbeUiKind::Ok(*latency_ms), tested_url: url, detail },
            RelayProbeState::Err { url, detail } => RelayProbeView { kind: RelayProbeUiKind::Err, tested_url: url, detail },
        };
        let auto = self.tasks.autostart();
        let mut sctx = SettingsViewContext {
            allow_peers: &allow_peers,
            allow_peer_input: &mut self.allow_peer_input,
            ca_pem_input: &mut self.ca_pem_input,
            relay_probe,
            autostart: AutostartView {
                supported: auto.supported, installed: auto.installed, running: auto.running,
                busy: self.tasks.autostart_busy(), state: &auto.state, detail: &auto.detail,
            },
            active_relay_url: active_relay.as_deref(),
            active_relay_ca_cert: active_ca.as_deref(),
        };
        let _ = render_settings_view(
            ui, self.workspace.home.settings_section, &mut self.console.draft, dirty,
            &mut sctx, theme, actions, settings_cmds,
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
                host_unattended_access: d.host_unattended_access,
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
