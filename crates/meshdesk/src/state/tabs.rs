//! 浏览器式单窗口多标签状态机（实现 1A 后台会话自动暂停与切回恢复）。

use super::session::{LinkPathKind, SessionId};

/// 标签页唯一标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabId {
    Home,
    Settings,
    Remote(SessionId),
    Files(SessionId),
}

/// 顶部标签条渲染所需的轻量元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabEntry {
    pub id: TabId,
    pub title: String,
    pub peer_id: Option<String>,
    pub closable: bool,
    pub path: LinkPathKind,
}

/// 切换标签后需要下发给 `session/` 层的后台生命周期指令（1A 策略核心）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabFocusDelta {
    pub paused_remote: Option<SessionId>,
    pub resumed_remote: Option<SessionId>,
}

/// 单窗口多标签容器。
#[derive(Debug, Clone)]
pub struct TabBarState {
    tabs: Vec<TabEntry>,
    active: TabId,
}

impl Default for TabBarState {
    fn default() -> Self {
        Self::new()
    }
}

impl TabBarState {
    pub fn new() -> Self {
        Self {
            tabs: vec![TabEntry {
                id: TabId::Home,
                title: "主页".to_string(),
                peer_id: None,
                closable: false,
                path: LinkPathKind::Connecting,
            }],
            active: TabId::Home,
        }
    }

    pub fn tabs(&self) -> &[TabEntry] {
        &self.tabs
    }

    pub fn active(&self) -> TabId {
        self.active
    }

    pub fn active_remote_session(&self) -> Option<SessionId> {
        match self.active {
            TabId::Remote(id) => Some(id),
            _ => None,
        }
    }

    /// 查找指定 peer 是否已打开对应类型的会话标签（去重复用）。
    pub fn find_remote_by_peer(&self, peer_id: &str) -> Option<SessionId> {
        self.tabs.iter().find_map(|t| match (t.id, t.peer_id.as_deref()) {
            (TabId::Remote(id), Some(p)) if p == peer_id => Some(id),
            _ => None,
        })
    }

    pub fn find_files_by_peer(&self, peer_id: &str) -> Option<SessionId> {
        self.tabs.iter().find_map(|t| match (t.id, t.peer_id.as_deref()) {
            (TabId::Files(id), Some(p)) if p == peer_id => Some(id),
            _ => None,
        })
    }

    /// 打开或激活标签页，并返回前后台远控会话切换增量。
    pub fn open_or_activate(&mut self, entry: TabEntry) -> TabFocusDelta {
        let target_id = entry.id;
        if !self.tabs.iter().any(|t| t.id == target_id) {
            self.tabs.push(entry);
        }
        self.activate(target_id)
    }

    /// 切换激活标签页，计算 1A 策略下的暂停与恢复目标。
    pub fn activate(&mut self, target: TabId) -> TabFocusDelta {
        if self.active == target || !self.tabs.iter().any(|t| t.id == target) {
            return TabFocusDelta {
                paused_remote: None,
                resumed_remote: None,
            };
        }
        let prev_remote = self.active_remote_session();
        self.active = target;
        let next_remote = self.active_remote_session();
        TabFocusDelta {
            paused_remote: if prev_remote != next_remote {
                prev_remote
            } else {
                None
            },
            resumed_remote: if prev_remote != next_remote {
                next_remote
            } else {
                None
            },
        }
    }

    /// 关闭可关闭标签页；主页标签永不可关闭。
    pub fn close(&mut self, target: TabId) -> Option<TabFocusDelta> {
        let idx = self.tabs.iter().position(|t| t.id == target)?;
        if !self.tabs[idx].closable {
            return None;
        }
        let was_active = self.active == target;
        self.tabs.remove(idx);

        if !was_active {
            return Some(TabFocusDelta {
                paused_remote: None,
                resumed_remote: None,
            });
        }

        let fallback_idx = idx.saturating_sub(1).min(self.tabs.len().saturating_sub(1));
        let next_tab = self.tabs[fallback_idx].id;
        self.active = next_tab;
        Some(TabFocusDelta {
            // 关闭的标签本身会被销毁，不额外发送 Pause；仅当落回另一个远控标签时恢复它
            paused_remote: None,
            resumed_remote: self.active_remote_session(),
        })
    }

    /// 更新指定标签页的链路状态点（直连绿色 / 中继琥珀色）。
    pub fn set_tab_path(&mut self, target: TabId, path: LinkPathKind) {
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == target) {
            tab.path = path;
        }
    }
}
