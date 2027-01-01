//! MeshDesk 单窗口多标签 `eframe::App` 壳层（严格事件驱动，零无条件 `request_repaint`）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use iroh::Endpoint;
use meshdesk_proto::InputEvent;
use tokio::runtime::Handle as TokioHandle;

use crate::console_state::ConsoleState;
use crate::console_tasks::{ConsoleTaskCoordinator, RepaintHook};
use crate::host_service::HostUiBridge;
use crate::remote_client::IrohRemoteClient;
use crate::render::texture_presenter::VideoTexturePresenter;
use crate::session::manager::{SessionEvent, SessionLaunchParams, SessionManager};
use crate::state::WorkspaceState;
use crate::state::actions::{StateEffect, UiAction};
use crate::state::session::SessionId;
use crate::state::tabs::TabId;
use crate::ui::home_devices::HomeDeviceCommand;
use crate::ui::modals::render_incoming_approval_modal;
use crate::ui::palette::UiTheme;
use crate::ui::session_toolbar::render_session_toolbar;
use crate::ui::session_viewport::{coalesce_input_events, render_session_viewport};
use crate::ui::settings_view::SettingsCommand;
use crate::ui::tab_bar::render_tab_bar;
use crate::ui::viewport_input::ViewportInputTracker;

use super::shell_host::IncomingHostSessionUi;

/// 单窗口多标签客户端主应用壳层。
pub struct MeshDeskShell {
    pub(super) local_peer_id: String,
    pub(super) local_ticket: String,
    pub(super) console: ConsoleState,
    pub(super) tasks: ConsoleTaskCoordinator,
    pub(super) workspace: WorkspaceState,
    pub(super) sessions: SessionManager,
    pub(super) host_bridge: Option<HostUiBridge>,
    pub(super) incoming_session: Option<IncomingHostSessionUi>,
    pub(super) presenters: HashMap<SessionId, VideoTexturePresenter>,
    input_trackers: HashMap<SessionId, ViewportInputTracker>,
    chat_drafts: HashMap<SessionId, String>,
    pub(super) notice_shown_at: Option<Instant>,
    pub(super) last_notice_key: Option<(String, bool)>,
    pub(super) allow_peer_input: String,
    pub(super) ca_pem_input: String,
    repaint_hook: RepaintHook,
}

impl MeshDeskShell {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        local_peer_id: String,
        local_ticket: String,
        console: ConsoleState,
        endpoint: Endpoint,
        rt_handle: TokioHandle,
        host_bridge: Option<HostUiBridge>,
    ) -> Self {
        let repaint_ctx = cc.egui_ctx.clone();
        let repaint_hook: RepaintHook = Arc::new(move || repaint_ctx.request_repaint());
        if let Some(b) = &host_bridge { b.set_repaint_hook(Arc::clone(&repaint_hook)); }
        let remote_client = Arc::new(IrohRemoteClient::new(endpoint.clone()));
        let tasks = ConsoleTaskCoordinator::new(rt_handle.clone(), remote_client);
        tasks.refresh_autostart_async(Some(Arc::clone(&repaint_hook)));
        let sessions = SessionManager::new(endpoint, rt_handle, Arc::clone(&repaint_hook));
        Self {
            local_peer_id, local_ticket, console, tasks, workspace: WorkspaceState::new(),
            sessions, host_bridge, incoming_session: None, presenters: HashMap::new(),
            input_trackers: HashMap::new(), chat_drafts: HashMap::new(), notice_shown_at: None,
            last_notice_key: None, allow_peer_input: String::new(), ca_pem_input: String::new(),
            repaint_hook,
        }
    }

    pub fn open_initial_session(&mut self, peer_id: String, view_only: bool) {
        let effects = self.workspace.apply(UiAction::OpenRemote {
            display_name: peer_id.clone(),
            peer_id,
            view_only,
        });
        self.run_effects(effects);
    }

    fn drain_background_events(&mut self) {
        self.drain_host_events();
        self.drain_file_events();
        let report = self.tasks.drain();
        for (message, is_error) in report.notices {
            let _ = self.workspace.apply(UiAction::SetNotice { message, is_error });
        }
        for ev in self.sessions.drain_events() {
            match ev {
                SessionEvent::StatusBanner {
                    session_id,
                    message,
                } => {
                    if let Some(s) = self.workspace.remotes.get_mut(&session_id) {
                        s.status_banner = message;
                    }
                }
                SessionEvent::Telemetry {
                    session_id,
                    telemetry,
                } => {
                    let _ = self
                        .workspace
                        .apply(UiAction::UpdateSessionTelemetry(session_id, telemetry));
                }
                SessionEvent::HostLocked {
                    session_id,
                    locked,
                    message,
                } => {
                    let effects = self
                        .workspace
                        .apply(UiAction::SetSessionHostLocked(session_id, locked, message));
                    self.run_effects(effects);
                }
                SessionEvent::ChatMessage { session_id, text } => {
                    let _ = self.workspace.apply(UiAction::ReceiveSessionChat(session_id, text));
                }
                SessionEvent::Disconnected { session_id, reason } => {
                    if let Some(p) = self.presenters.get_mut(&session_id) {
                        p.clear();
                    }
                    if let Some(s) = self.workspace.remotes.get_mut(&session_id) {
                        s.status_banner = reason.clone();
                    }
                    let _ = self.workspace.apply(UiAction::SetNotice {
                        message: reason,
                        is_error: true,
                    });
                }
            }
        }
    }

    fn run_effects(&mut self, effects: Vec<StateEffect>) {
        for eff in effects {
            match &eff {
                StateEffect::StartRemoteSession {
                    session_id,
                    peer_id,
                    view_only,
                } => match self
                    .console
                    .resolve_peer_target(Some(peer_id), Some(Duration::from_secs(15)))
                {
                    Ok(target) => {
                        let d = &self.console.draft;
                        self.sessions.start_remote(
                            *session_id,
                            SessionLaunchParams {
                                addr: target.addr,
                                access_token: target.access_token,
                                max_width: d.client_max_width,
                                fps: d.client_fps,
                                bitrate_kbps: d.client_bitrate_kbps,
                                monitor_index: d.client_monitor,
                                view_only: *view_only,
                                codec_backend: Some(d.codec_backend.clone()),
                            },
                        );
                        self.presenters
                            .insert(*session_id, VideoTexturePresenter::new());
                    }
                    Err(err) => {
                        let _ = self.workspace.apply(UiAction::SetNotice {
                            message: format!("无法解析远端目标：{err}"),
                            is_error: true,
                        });
                    }
                },
                StateEffect::StartFileSession { session_id, peer_id } => {
                    self.start_file_session(*session_id, peer_id);
                }
                StateEffect::PauseSessionVideo(id) => {
                    if let Some(p) = self.presenters.get_mut(id) {
                        p.clear();
                    }
                    self.input_trackers.remove(id);
                    self.sessions.execute_effect(&eff);
                }
                StateEffect::CloseSession(id) => {
                    self.presenters.remove(id); self.input_trackers.remove(id); self.chat_drafts.remove(id);
                    self.sessions.execute_effect(&eff);
                }
                StateEffect::ResolveIncomingApproval { request_id, accepted, allow_input, allow_audio, allow_file_transfer, allow_clipboard } => {
                    self.resolve_incoming_approval(*request_id, *accepted, *allow_input, *allow_audio, *allow_file_transfer, *allow_clipboard);
                }
                _ => self.sessions.execute_effect(&eff),
            }
        }
    }

    fn handle_home_commands(&mut self, cmds: Vec<HomeDeviceCommand>) {
        for cmd in cmds {
            match cmd {
                HomeDeviceCommand::PingTarget(target) => {
                    match self
                        .console
                        .resolve_peer_target(Some(&target), Some(Duration::from_secs(10)))
                    {
                        Ok(pt) => self
                            .tasks
                            .start_ping_probe(pt, Arc::clone(&self.repaint_hook)),
                        Err(err) => {
                            let _ = self.workspace.apply(UiAction::SetNotice {
                                message: err.to_string(),
                                is_error: true,
                            });
                        }
                    }
                }
                HomeDeviceCommand::TogglePin(idx) => {
                    let _ = self.console.toggle_device_pin(idx);
                }
            }
        }
    }

    fn handle_settings_commands(&mut self, cmds: Vec<SettingsCommand>) {
        for cmd in cmds {
            match cmd {
                SettingsCommand::Save => match self.console.save() {
                    Ok(out) => {
                        let _ = self.workspace.apply(UiAction::SetNotice {
                            message: out.message,
                            is_error: false,
                        });
                    }
                    Err(err) => {
                        let _ = self.workspace.apply(UiAction::SetNotice {
                            message: err.to_string(),
                            is_error: true,
                        });
                    }
                },
                SettingsCommand::Discard => {
                    self.console.discard_changes();
                    let _ = self.workspace.apply(UiAction::SetNotice {
                        message: "已放弃未保存的配置更改".to_string(),
                        is_error: false,
                    });
                }
                SettingsCommand::ManualCleanup => {
                    let out = self.console.run_manual_cleanup();
                    let _ = self.workspace.apply(UiAction::SetNotice {
                        message: out.message,
                        is_error: false,
                    });
                }
                SettingsCommand::TestRelay { url, ca_cert } => {
                    self.tasks
                        .start_relay_probe(url, ca_cert, Arc::clone(&self.repaint_hook));
                }
                SettingsCommand::ImportRelayCaPem(pem) => match self.console.import_relay_ca_pem(&pem) {
                    Ok(saved) => {
                        self.ca_pem_input.clear();
                        let _ = self.workspace.apply(UiAction::SetNotice {
                            message: format!(
                                "私有 CA 已导入至 {}（可先点「测试中继连接」，再点底部「保存并应用」）",
                                saved.display()
                            ),
                            is_error: false,
                        });
                    }
                    Err(err) => {
                        let _ = self.workspace.apply(UiAction::SetNotice {
                            message: format!("导入私有 CA 失败：{err}"),
                            is_error: true,
                        });
                    }
                },
                SettingsCommand::AddAllowPeers(raw) => {
                    let added = self.console.add_allow_peers_raw(&raw);
                    let msg = if added > 0 {
                        format!("已添加 {added} 个信任节点（请点击底部「保存并应用」落盘）")
                    } else {
                        "未新增节点（可能为空或已存在）".to_string()
                    };
                    let _ = self.workspace.apply(UiAction::SetNotice {
                        message: msg,
                        is_error: added == 0,
                    });
                }
                SettingsCommand::RemoveAllowPeer(idx) => {
                    let _ = self.console.remove_allow_peer(idx);
                }
                SettingsCommand::InstallAutostart => {
                    self.tasks
                        .start_autostart_install(None, Arc::clone(&self.repaint_hook));
                }
                SettingsCommand::UninstallAutostart => {
                    self.tasks
                        .start_autostart_uninstall(Arc::clone(&self.repaint_hook));
                }
            }
        }
    }
}

impl eframe::App for MeshDeskShell {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_background_events();

        let theme = UiTheme::for_dark(self.workspace.home.dark_mode);
        let mut actions = Vec::new();
        let mut home_cmds = Vec::new();
        let mut settings_cmds = Vec::new();
        let mut pending_inputs: Vec<(SessionId, InputEvent)> = Vec::new();

        self.handle_global_shortcuts(ctx, &mut actions, &mut settings_cmds);

        if !self.workspace.is_immersive_fullscreen() {
            render_tab_bar(
                ctx,
                &self.workspace.tabs,
                self.workspace.home.dark_mode,
                theme,
                &mut actions,
            );
        }

        let active_tab = self.workspace.tabs.active();
        let central_margin = if matches!(active_tab, TabId::Remote(_)) {
            egui::Margin::same(0)
        } else {
            egui::Margin::same(12)
        };
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme.bg_canvas)
                    .inner_margin(central_margin),
            )
            .show(ctx, |ui| match active_tab {
                TabId::Home => self.render_home_tab(ui, theme, &mut actions, &mut home_cmds),
                TabId::Settings => {
                    self.render_settings_tab(ui, theme, &mut actions, &mut settings_cmds);
                }
                TabId::Remote(sid) => {
                    if let Some(frame) = self.sessions.take_latest_frame(sid) {
                        if let (Some(sess), Some(pres)) = (self.workspace.remotes.get_mut(&sid), self.presenters.get_mut(&sid)) {
                            pres.present_if_newer(ctx, &format!("meshdesk_remote_{}", sid.0), &frame, sess.scale_mode);
                            let st = pres.upload_stats();
                            (sess.telemetry.partial_uploads, sess.telemetry.full_uploads, sess.telemetry.skipped_static_frames) =
                                (st.partial_uploads, st.full_uploads, st.skipped_static);
                        }
                        self.sessions.recycle_frame(frame);
                    }
                    self.sync_active_remote_viewport(ctx, ui.available_size(), sid);
                    if let (Some(sess), Some(pres)) =
                        (self.workspace.remotes.get(&sid), self.presenters.get(&sid))
                    {
                        let tracker = self.input_trackers.entry(sid).or_default();
                        let draft = self.chat_drafts.entry(sid).or_default();
                        let mut sess_inputs = Vec::new();
                        render_session_viewport(
                            ui,
                            sess,
                            pres,
                            tracker,
                            draft,
                            theme,
                            &mut actions,
                            &mut sess_inputs,
                        );
                        for ev in coalesce_input_events(sess_inputs) {
                            pending_inputs.push((sid, ev));
                        }
                        render_session_toolbar(ctx, sess, theme, &mut actions);
                    }
                }
                TabId::Files(sid) => self.render_files_tab(ctx, ui, theme, sid),
            });

        self.render_host_session_overlay(ctx, theme);
        self.render_notice_toast(ctx, theme, &mut actions);
        if let Some(prompt) = self.workspace.home.incoming_prompt.as_mut() {
            render_incoming_approval_modal(ctx, prompt, theme, &mut actions);
        }

        for (sid, ev) in pending_inputs {
            self.sessions.send_input(sid, ev);
        }
        for act in actions {
            let eff = self.workspace.apply(act);
            self.run_effects(eff);
        }
        self.handle_home_commands(home_cmds);
        self.handle_settings_commands(settings_cmds);
        self.sync_notice_timer();
    }
}
