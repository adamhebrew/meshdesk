use anyhow::{Result, bail};
use iroh::RelayUrl;
use meshdesk_transport::{
    config::{
        DEFAULT_MAX_SCREENSHOTS_MB, DEFAULT_MAX_TRANSFER_DIR_MB, DEFAULT_MAX_UPLOAD_FILE_MB,
    },
    resolve_target_addr,
};

use crate::runtime_config::{
    DEFAULT_BITRATE_KBPS, DEFAULT_FPS, DEFAULT_KEY_FILE, DEFAULT_MAX_WIDTH, DEFAULT_MONITOR,
    DEFAULT_TRANSFER_DIR,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityPosture {
    pub score: usize,
    pub has_relay: bool,
    pub has_token: bool,
    pub has_allowlist: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DeviceDraft {
    pub name: String,
    pub peer_id: String,
    pub group: String,
    pub note: String,
    pub pinned: bool,
}

#[derive(Debug, Clone)]
pub struct SaveOutcome {
    #[allow(dead_code)]
    pub restart_required: bool,
    pub rendered_toml: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct CleanupOutcome {
    #[allow(dead_code)]
    pub removed_part_files: usize,
    #[allow(dead_code)]
    pub pruned_screenshots: usize,
    #[allow(dead_code)]
    pub truncated_logs: usize,
    #[allow(dead_code)]
    pub reclaimed_bytes: u64,
    pub message: String,
}

/// 可直接由 UI 表单双向绑定的配置草稿字段集合（零 `egui`/`eframe` 依赖）。
#[derive(Debug, Clone)]
pub struct ConfigDraft {
    pub quick_target: String,

    // common
    pub relay_url_str: String,
    pub relay_ca_cert_str: String,
    pub key_path_str: String,
    pub access_token_str: String,
    pub codec_backend: String,

    // host
    pub host_enabled: bool,
    pub host_allow_input: bool,
    pub host_file_transfer: bool,
    pub host_clipboard: bool,
    pub host_audio: bool,
    pub host_monitor: usize,
    pub host_transfer_dir: String,
    pub host_max_upload_mb: u64,
    pub host_max_transfer_dir_mb: u64,
    pub host_bitrate_kbps: u32,
    pub host_access_token: String,
    pub host_unattended_access: bool,

    // client
    pub client_peer_id: String,
    pub client_access_token: String,
    pub client_max_width: u16,
    pub client_fps: u8,
    pub client_bitrate_kbps: u32,
    pub client_monitor: usize,
    pub client_view_only: bool,
    pub client_clipboard: bool,
    pub client_audio: bool,
    pub client_auto_reconnect: bool,
    pub client_max_screenshots_mb: u64,
    pub client_auto_aspect_snap: bool,
    pub client_scale_filter: String,
    pub client_match_host_display_mode: bool,
    pub client_preferred_remote_resolution: String,
}

impl Default for ConfigDraft {
    fn default() -> Self {
        Self {
            quick_target: String::new(),
            relay_url_str: String::new(),
            relay_ca_cert_str: String::new(),
            key_path_str: DEFAULT_KEY_FILE.to_string(),
            access_token_str: String::new(),
            codec_backend: "auto".to_string(),
            host_enabled: true,
            host_allow_input: true,
            host_file_transfer: true,
            host_clipboard: true,
            host_audio: true,
            host_monitor: DEFAULT_MONITOR,
            host_transfer_dir: DEFAULT_TRANSFER_DIR.to_string(),
            host_max_upload_mb: DEFAULT_MAX_UPLOAD_FILE_MB,
            host_max_transfer_dir_mb: DEFAULT_MAX_TRANSFER_DIR_MB,
            host_bitrate_kbps: DEFAULT_BITRATE_KBPS,
            host_access_token: String::new(),
            host_unattended_access: true,
            client_peer_id: String::new(),
            client_access_token: String::new(),
            client_max_width: DEFAULT_MAX_WIDTH,
            client_fps: DEFAULT_FPS,
            client_bitrate_kbps: DEFAULT_BITRATE_KBPS,
            client_monitor: DEFAULT_MONITOR,
            client_view_only: false,
            client_clipboard: true,
            client_audio: true,
            client_auto_reconnect: true,
            client_max_screenshots_mb: DEFAULT_MAX_SCREENSHOTS_MB,
            client_auto_aspect_snap: true,
            client_scale_filter: "auto".to_string(),
            client_match_host_display_mode: false,
            client_preferred_remote_resolution: String::new(),
        }
    }
}

impl ConfigDraft {
    /// 比较除临时 `quick_target` 以外的所有持久化设置字段是否完全一致，
    /// 用于自动检测草稿是否有未保存修改（避免 UI 漏调 `mark_dirty()` 导致保存按钮永不出现）。
    pub fn settings_eq(&self, other: &Self) -> bool {
        self.relay_url_str == other.relay_url_str
            && self.relay_ca_cert_str == other.relay_ca_cert_str
            && self.key_path_str == other.key_path_str
            && self.access_token_str == other.access_token_str
            && self.codec_backend == other.codec_backend
            && self.host_enabled == other.host_enabled
            && self.host_allow_input == other.host_allow_input
            && self.host_file_transfer == other.host_file_transfer
            && self.host_clipboard == other.host_clipboard
            && self.host_audio == other.host_audio
            && self.host_monitor == other.host_monitor
            && self.host_transfer_dir == other.host_transfer_dir
            && self.host_max_upload_mb == other.host_max_upload_mb
            && self.host_max_transfer_dir_mb == other.host_max_transfer_dir_mb
            && self.host_bitrate_kbps == other.host_bitrate_kbps
            && self.host_access_token == other.host_access_token
            && self.host_unattended_access == other.host_unattended_access
            && self.client_peer_id == other.client_peer_id
            && self.client_access_token == other.client_access_token
            && self.client_max_width == other.client_max_width
            && self.client_fps == other.client_fps
            && self.client_bitrate_kbps == other.client_bitrate_kbps
            && self.client_monitor == other.client_monitor
            && self.client_view_only == other.client_view_only
            && self.client_clipboard == other.client_clipboard
            && self.client_audio == other.client_audio
            && self.client_auto_reconnect == other.client_auto_reconnect
            && self.client_max_screenshots_mb == other.client_max_screenshots_mb
            && self.client_auto_aspect_snap == other.client_auto_aspect_snap
            && self.client_scale_filter == other.client_scale_filter
            && self.client_match_host_display_mode == other.client_match_host_display_mode
            && self.client_preferred_remote_resolution == other.client_preferred_remote_resolution
    }
}

pub fn parse_target_auto(
    raw_target: &str,
    relay_url: Option<&RelayUrl>,
) -> Result<(bool, iroh::EndpointAddr)> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        bail!("请先填写远端节点 ID 或连接凭证");
    }
    if let Ok(addr) = resolve_target_addr(Some(trimmed), None, relay_url) {
        return Ok((true, addr));
    }
    let addr = resolve_target_addr(None, Some(trimmed), relay_url)?;
    Ok((false, addr))
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.2} GiB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.2} MiB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}
