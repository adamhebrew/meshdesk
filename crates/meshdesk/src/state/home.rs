//! 主页视图、设置导航与远端呼入审批弹窗的无头状态。

/// 主页右侧设备区子标签（对应 RustDesk 最近会话 / 收藏 / 设备簿）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HomeSubTab {
    #[default]
    Recent,
    Favorites,
    AddressBook,
}

/// 主页设备展示形态（卡片网格 / 紧凑表格）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HomeViewMode {
    #[default]
    Grid,
    List,
}

/// 独立「设置」标签页的左侧分组导航。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsSection {
    #[default]
    General,
    Security,
    Network,
    Display,
    Storage,
}

/// 远端呼入连接审批请求（交互式授权弹窗状态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingApprovalPrompt {
    pub request_id: u64,
    pub caller_peer_id: String,
    pub caller_label: String,
    pub allow_input: bool,
    pub allow_audio: bool,
    pub allow_file_transfer: bool,
    pub allow_clipboard: bool,
}

/// 轻量底部通知横幅。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeBanner {
    pub message: String,
    pub is_error: bool,
}

/// 主页与全局壳层的纯 UI 状态。
#[derive(Debug, Clone)]
pub struct HomeUiState {
    pub dark_mode: bool,
    pub sub_tab: HomeSubTab,
    pub view_mode: HomeViewMode,
    pub search_keyword: String,
    pub group_filter: String,
    pub settings_section: SettingsSection,
    pub reveal_access_token: bool,
    pub incoming_prompt: Option<IncomingApprovalPrompt>,
    pub notice: Option<NoticeBanner>,
}

impl Default for HomeUiState {
    fn default() -> Self {
        Self {
            dark_mode: true,
            sub_tab: HomeSubTab::Recent,
            view_mode: HomeViewMode::Grid,
            search_keyword: String::new(),
            group_filter: "全部".to_string(),
            settings_section: SettingsSection::General,
            reveal_access_token: false,
            incoming_prompt: None,
            notice: None,
        }
    }
}
