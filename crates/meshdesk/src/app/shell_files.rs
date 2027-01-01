//! `MeshDeskShell` 的同进程文件传输标签页绑定（事件排空、目标解析与命令调度）。

use std::path::PathBuf;

use eframe::egui;

use crate::session::file_worker::{DEFAULT_FILE_CONNECT_TIMEOUT, FileSessionEvent};
use crate::state::actions::UiAction;
use crate::state::session::SessionId;
use crate::state::tabs::TabId;
use crate::ui::file_transfer_view::{FileViewCommand, render_file_transfer_view};
use crate::ui::palette::UiTheme;

use super::shell::MeshDeskShell;

impl MeshDeskShell {
    /// 初始化文件传输标签页的默认本地下载目录并立即拉取远端共享目录列表。
    pub(super) fn start_file_session(&mut self, session_id: SessionId, peer_id: &str) {
        let default_dir = self.console.resolved_transfer_dir();
        if let Some(fs) = self.workspace.file_sessions.get_mut(&session_id)
            && fs.local_download_dir.trim().is_empty()
        {
            fs.local_download_dir = default_dir.display().to_string();
        }
        self.trigger_file_list(session_id, peer_id);
    }

    fn trigger_file_list(&mut self, session_id: SessionId, peer_id: &str) {
        match self
            .console
            .resolve_peer_target(Some(peer_id), Some(DEFAULT_FILE_CONNECT_TIMEOUT))
        {
            Ok(target) => {
                if let Some(fs) = self.workspace.file_sessions.get_mut(&session_id) {
                    fs.busy = true;
                    fs.last_error = None;
                    fs.status_message = "正在拉取远端共享目录...".to_string();
                }
                self.sessions.files.list_remote(session_id, target);
            }
            Err(err) => {
                if let Some(fs) = self.workspace.file_sessions.get_mut(&session_id) {
                    fs.busy = false;
                    fs.last_error = Some(format!("无法解析远端目标：{err}"));
                }
            }
        }
    }

    /// 排空后台 `FileSessionManager` 事件并更新对应标签页状态。
    pub(super) fn drain_file_events(&mut self) {
        let mut to_refresh: Vec<(SessionId, String)> = Vec::new();
        for ev in self.sessions.files.drain_events() {
            match ev {
                FileSessionEvent::Listed {
                    session_id,
                    dir,
                    files,
                    path,
                } => {
                    self.workspace.tabs.set_tab_path(TabId::Files(session_id), path);
                    if let Some(fs) = self.workspace.file_sessions.get_mut(&session_id) {
                        fs.busy = false;
                        fs.progress = None;
                        fs.last_error = None;
                        fs.path = path;
                        fs.remote_dir = dir;
                        fs.status_message = format!("已刷新，共 {} 个文件", files.len());
                        fs.remote_files = files;
                    }
                }
                FileSessionEvent::Progress {
                    session_id,
                    progress,
                } => {
                    if let Some(fs) = self.workspace.file_sessions.get_mut(&session_id) {
                        fs.busy = true;
                        fs.progress = Some(progress);
                    }
                }
                FileSessionEvent::Completed {
                    session_id,
                    summary,
                    refresh_list,
                    path,
                } => {
                    if let Some(p) = path {
                        self.workspace.tabs.set_tab_path(TabId::Files(session_id), p);
                    }
                    if let Some(fs) = self.workspace.file_sessions.get_mut(&session_id) {
                        fs.busy = false;
                        fs.progress = None;
                        fs.last_error = None;
                        if let Some(p) = path {
                            fs.path = p;
                        }
                        fs.status_message = summary.clone();
                        if refresh_list {
                            to_refresh.push((session_id, fs.peer_id.clone()));
                        }
                    }
                    let _ = self.workspace.apply(UiAction::SetNotice {
                        message: summary,
                        is_error: false,
                    });
                }
                FileSessionEvent::Failed {
                    session_id,
                    message,
                } => {
                    if let Some(fs) = self.workspace.file_sessions.get_mut(&session_id) {
                        fs.busy = false;
                        fs.progress = None;
                        fs.last_error = Some(message.clone());
                    }
                    let _ = self.workspace.apply(UiAction::SetNotice {
                        message,
                        is_error: true,
                    });
                }
            }
        }
        for (sid, peer_id) in to_refresh {
            self.trigger_file_list(sid, &peer_id);
        }
    }

    /// 渲染文件传输标签页并执行用户触发的刷新/上传/下载命令。
    pub(super) fn render_files_tab(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        theme: UiTheme,
        sid: SessionId,
    ) {
        let Some((peer_id, cmds)) = self
            .workspace
            .file_sessions
            .get_mut(&sid)
            .map(|fs| (fs.peer_id.clone(), render_file_transfer_view(ctx, ui, fs, theme)))
        else {
            return;
        };

        for cmd in cmds {
            match cmd {
                FileViewCommand::Refresh => self.trigger_file_list(sid, &peer_id),
                FileViewCommand::PushPath(raw_path) => {
                    let local_path = PathBuf::from(raw_path.trim());
                    match self
                        .console
                        .resolve_peer_target(Some(&peer_id), Some(DEFAULT_FILE_CONNECT_TIMEOUT))
                    {
                        Ok(target) => {
                            if let Some(fs) = self.workspace.file_sessions.get_mut(&sid) {
                                fs.busy = true;
                                fs.last_error = None;
                                fs.status_message = format!("正在上传 {}...", local_path.display());
                            }
                            self.sessions.files.push_path(sid, target, local_path);
                        }
                        Err(err) => {
                            if let Some(fs) = self.workspace.file_sessions.get_mut(&sid) {
                                fs.last_error = Some(format!("无法解析远端目标：{err}"));
                            }
                        }
                    }
                }
                FileViewCommand::PullFile {
                    remote_name,
                    dest_dir,
                } => {
                    let dir = if dest_dir.trim().is_empty() {
                        self.console.resolved_transfer_dir()
                    } else {
                        PathBuf::from(dest_dir.trim())
                    };
                    match self
                        .console
                        .resolve_peer_target(Some(&peer_id), Some(DEFAULT_FILE_CONNECT_TIMEOUT))
                    {
                        Ok(target) => {
                            if let Some(fs) = self.workspace.file_sessions.get_mut(&sid) {
                                fs.busy = true;
                                fs.last_error = None;
                                fs.status_message = format!("正在下载 {remote_name}...");
                            }
                            self.sessions
                                .files
                                .pull_file(sid, target, remote_name, dir);
                        }
                        Err(err) => {
                            if let Some(fs) = self.workspace.file_sessions.get_mut(&sid) {
                                fs.last_error = Some(format!("无法解析远端目标：{err}"));
                            }
                        }
                    }
                }
            }
        }
    }
}
