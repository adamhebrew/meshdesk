//! MeshDesk 客户端纯无头状态机（MVU 单向数据流核心）。
//!
//! 本模块严禁引入 `eframe`/`egui`/`winit`/`softbuffer`/`iroh`/`meshdesk_transport`/`tokio`，
//! 所有状态变更均通过 `WorkspaceState::apply(UiAction) -> Vec<StateEffect>` 完成，
//! 保证可在无 GUI 环境下做 100% 确定性单元测试。

pub mod actions;
pub mod home;
pub mod session;
mod session_reducer;
pub mod tabs;

#[cfg(test)]
mod tests;

use std::collections::HashMap;

pub use actions::{StateEffect, UiAction};
use home::{HomeUiState, NoticeBanner};
use session::{FileSessionState, LinkPathKind, RemoteSessionState, SessionId};
use tabs::{TabBarState, TabEntry, TabFocusDelta, TabId};

/// 单窗口多标签客户端的根无头状态。
#[derive(Debug, Clone)]
pub struct WorkspaceState {
    next_session_seq: u64,
    pub tabs: TabBarState,
    pub home: HomeUiState,
    pub remotes: HashMap<SessionId, RemoteSessionState>,
    pub file_sessions: HashMap<SessionId, FileSessionState>,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkspaceState {
    pub fn new() -> Self {
        Self {
            next_session_seq: 1,
            tabs: TabBarState::new(),
            home: HomeUiState::default(),
            remotes: HashMap::new(),
            file_sessions: HashMap::new(),
        }
    }

    pub fn active_remote(&self) -> Option<&RemoteSessionState> {
        self.tabs
            .active_remote_session()
            .and_then(|id| self.remotes.get(&id))
    }

    pub fn is_immersive_fullscreen(&self) -> bool {
        self.active_remote().is_some_and(|s| s.fullscreen)
    }

    fn alloc_session_id(&mut self) -> SessionId {
        let id = SessionId(self.next_session_seq);
        self.next_session_seq += 1;
        id
    }

    fn apply_focus_delta(&mut self, delta: TabFocusDelta, effects: &mut Vec<StateEffect>) {
        if let Some(paused) = delta.paused_remote {
            if let Some(sess) = self.remotes.get_mut(&paused) {
                sess.background_paused = true;
                sess.open_popover = None;
            }
            effects.push(StateEffect::ReleaseSessionInputs(paused));
            effects.push(StateEffect::PauseSessionVideo(paused));
        }
        if let Some(resumed) = delta.resumed_remote {
            if let Some(sess) = self.remotes.get_mut(&resumed) {
                sess.background_paused = false;
            }
            effects.push(StateEffect::ResumeSessionVideo(resumed));
        }
    }

    /// 纯函数式状态转移入口：消费一个 `UiAction`，更新内部状态并返回待执行副作用列表。
    pub fn apply(&mut self, action: UiAction) -> Vec<StateEffect> {
        let mut effects = Vec::new();
        match action {
            UiAction::OpenRemote {
                peer_id,
                display_name,
                view_only,
            } => self.handle_open_remote(peer_id, display_name, view_only, &mut effects),
            UiAction::OpenFiles {
                peer_id,
                display_name,
            } => self.handle_open_files(peer_id, display_name, &mut effects),
            UiAction::OpenSettings(sec) => {
                self.home.settings_section = sec;
                let delta = self.tabs.open_or_activate(TabEntry {
                    id: TabId::Settings,
                    title: "设置".to_string(),
                    peer_id: None,
                    closable: true,
                    path: LinkPathKind::Connecting,
                });
                self.apply_focus_delta(delta, &mut effects);
            }
            UiAction::ActivateTab(tab_id) => {
                let delta = self.tabs.activate(tab_id);
                self.apply_focus_delta(delta, &mut effects);
            }
            UiAction::CloseTab(tab_id) => {
                if let Some(delta) = self.tabs.close(tab_id) {
                    match tab_id {
                        TabId::Remote(id) => {
                            self.remotes.remove(&id);
                            effects.push(StateEffect::CloseSession(id));
                        }
                        TabId::Files(id) => {
                            self.file_sessions.remove(&id);
                            effects.push(StateEffect::CloseSession(id));
                        }
                        TabId::Home | TabId::Settings => {}
                    }
                    self.apply_focus_delta(delta, &mut effects);
                }
            }
            UiAction::ToggleTheme => self.home.dark_mode = !self.home.dark_mode,
            UiAction::SetHomeSubTab(st) => self.home.sub_tab = st,
            UiAction::SetHomeViewMode(vm) => self.home.view_mode = vm,
            UiAction::SetHomeSearch(kw) => self.home.search_keyword = kw,
            UiAction::SetHomeGroupFilter(g) => self.home.group_filter = g,
            UiAction::SetSettingsSection(sec) => self.home.settings_section = sec,
            UiAction::ToggleRevealToken => {
                self.home.reveal_access_token = !self.home.reveal_access_token;
            }
            UiAction::SetNotice { message, is_error } => {
                self.home.notice = Some(NoticeBanner { message, is_error });
            }
            UiAction::DismissNotice => self.home.notice = None,
            UiAction::ShowIncomingPrompt(p) => self.home.incoming_prompt = Some(p),
            UiAction::AcceptIncomingPrompt => {
                if let Some(p) = self.home.incoming_prompt.take() {
                    effects.push(StateEffect::ResolveIncomingApproval {
                        request_id: p.request_id,
                        accepted: true,
                        allow_input: p.allow_input,
                        allow_audio: p.allow_audio,
                        allow_file_transfer: p.allow_file_transfer,
                        allow_clipboard: p.allow_clipboard,
                    });
                }
            }
            UiAction::RejectIncomingPrompt => {
                if let Some(p) = self.home.incoming_prompt.take() {
                    effects.push(StateEffect::ResolveIncomingApproval {
                        request_id: p.request_id,
                        accepted: false,
                        allow_input: false,
                        allow_audio: false,
                        allow_file_transfer: false,
                        allow_clipboard: false,
                    });
                }
            }
            other => self.apply_session_action(other, &mut effects),
        }
        effects
    }

    fn handle_open_remote(
        &mut self,
        peer_id: String,
        display_name: String,
        view_only: bool,
        effects: &mut Vec<StateEffect>,
    ) {
        let peer = peer_id.trim().to_string();
        if peer.is_empty() {
            return;
        }
        if let Some(existing_id) = self.tabs.find_remote_by_peer(&peer) {
            let delta = self.tabs.activate(TabId::Remote(existing_id));
            self.apply_focus_delta(delta, effects);
            return;
        }
        let id = self.alloc_session_id();
        let title = if display_name.trim().is_empty() {
            peer.clone()
        } else {
            display_name.trim().to_string()
        };
        self.remotes.insert(
            id,
            RemoteSessionState::new(id, peer.clone(), title.clone(), view_only),
        );
        let delta = self.tabs.open_or_activate(TabEntry {
            id: TabId::Remote(id),
            title,
            peer_id: Some(peer.clone()),
            closable: true,
            path: LinkPathKind::Connecting,
        });
        if let Some(paused) = delta.paused_remote {
            if let Some(sess) = self.remotes.get_mut(&paused) {
                sess.background_paused = true;
                sess.open_popover = None;
            }
            effects.push(StateEffect::ReleaseSessionInputs(paused));
            effects.push(StateEffect::PauseSessionVideo(paused));
        }
        effects.push(StateEffect::StartRemoteSession {
            session_id: id,
            peer_id: peer,
            view_only,
        });
    }

    fn handle_open_files(
        &mut self,
        peer_id: String,
        display_name: String,
        effects: &mut Vec<StateEffect>,
    ) {
        let peer = peer_id.trim().to_string();
        if peer.is_empty() {
            return;
        }
        if let Some(existing_id) = self.tabs.find_files_by_peer(&peer) {
            let delta = self.tabs.activate(TabId::Files(existing_id));
            self.apply_focus_delta(delta, effects);
            return;
        }
        let id = self.alloc_session_id();
        let title = format!(
            "{} · 文件",
            if display_name.trim().is_empty() {
                &peer
            } else {
                display_name.trim()
            }
        );
        self.file_sessions
            .insert(id, FileSessionState::new(id, peer.clone(), display_name));
        let delta = self.tabs.open_or_activate(TabEntry {
            id: TabId::Files(id),
            title,
            peer_id: Some(peer.clone()),
            closable: true,
            path: LinkPathKind::Connecting,
        });
        self.apply_focus_delta(delta, effects);
        effects.push(StateEffect::StartFileSession {
            session_id: id,
            peer_id: peer,
        });
    }
}
