mod resolver;
#[cfg(test)]
mod tests;

use std::path::PathBuf;

use anyhow::{Context, Result};
use iroh::RelayUrl;
use meshdesk_transport::storage::StoragePolicy;
use serde::{Deserialize, Serialize};

use crate::host_service::HostRuntimeConfig;

pub use resolver::{build_session_spec_from_app, resolve_host_config, resolve_runtime};

/// 默认节点持久化私钥文件名。
pub const DEFAULT_KEY_FILE: &str = "meshdesk.key";
/// 默认本机文件传输共享目录名。
pub const DEFAULT_TRANSFER_DIR: &str = "meshdesk-shared";
/// 默认远控画面最大编码宽度（0 表示不限，原生直出最高 4K/Retina）。
pub const DEFAULT_MAX_WIDTH: u16 = 0;
/// 默认目标帧率。
pub const DEFAULT_FPS: u8 = 30;
/// 默认初始码率上限（kbps，运行时随分辨率与 BPP 动态联动）。
pub const DEFAULT_BITRATE_KBPS: u32 = 8000;
/// 默认显示器编号。
pub const DEFAULT_MONITOR: usize = 0;

pub const MIN_UPLOAD_FILE_MB: u64 = 1;
pub const MAX_UPLOAD_FILE_MB: u64 = 4096;
pub const MIN_TRANSFER_DIR_MB: u64 = 16;
pub const MAX_TRANSFER_DIR_MB: u64 = 16384;
pub const MIN_SCREENSHOTS_MB: u64 = 10;
pub const MAX_SCREENSHOTS_MB: u64 = 4096;
pub const MIN_FPS: u8 = 5;
pub const MAX_FPS: u8 = 60;

pub fn clamp_upload_file_mb(mb: u64) -> u64 {
    mb.clamp(MIN_UPLOAD_FILE_MB, MAX_UPLOAD_FILE_MB)
}

pub fn clamp_transfer_dir_mb(mb: u64) -> u64 {
    mb.clamp(MIN_TRANSFER_DIR_MB, MAX_TRANSFER_DIR_MB)
}

pub fn clamp_screenshots_mb(mb: u64) -> u64 {
    mb.clamp(MIN_SCREENSHOTS_MB, MAX_SCREENSHOTS_MB)
}

pub fn clamp_fps(fps: u8) -> u8 {
    fps.clamp(MIN_FPS, MAX_FPS)
}

fn default_true() -> bool {
    true
}

fn default_scale_filter() -> String {
    "auto".to_string()
}

/// 解析用户手动指定的远端分辨率字符串（如 `"1920x1080"` / `"2560×1440"`），无效或 `"auto"` 返回 `None`。
pub fn parse_resolution_preset(raw: &str) -> Option<(u16, u16)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    let normalized = trimmed.replace(['×', 'X'], "x");
    let (w_str, h_str) = normalized.split_once('x')?;
    let w: u16 = w_str.trim().parse().ok()?;
    let h: u16 = h_str.trim().parse().ok()?;
    if (640..=7680).contains(&w) && (360..=4320).contains(&h) {
        Some((w, h))
    } else {
        None
    }
}

pub(crate) fn normalize_scale_filter(raw: Option<&str>) -> String {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("nearest") => "nearest".to_string(),
        Some("bilinear") => "bilinear".to_string(),
        _ => "auto".to_string(),
    }
}

/// CLI 覆盖参数（由 `main.rs::Args` 映射而来，不含一次性系统动作标志）。
#[derive(Debug, Default, Clone)]
pub struct CliOverrides {
    pub relay_url: Option<RelayUrl>,
    pub relay_ca_cert: Option<PathBuf>,
    pub key_path: Option<PathBuf>,
    pub access_token: Option<String>,
    pub enable_n0_discovery: bool,
    pub allow_peers: Vec<String>,
    pub transfer_dir: Option<PathBuf>,
    pub no_file_transfer: bool,
    pub no_input: bool,
    pub no_clipboard: bool,
    pub no_audio: bool,
    pub no_host: bool,
    pub ticket: Option<String>,
    pub peer_id: Option<String>,
    pub send_file: Option<PathBuf>,
    pub remote_name: Option<String>,
    pub pull_file: Option<String>,
    pub out: Option<PathBuf>,
    pub list_remote_files: bool,
    pub max_width: Option<u16>,
    pub fps: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    pub monitor: Option<usize>,
    pub view_only: bool,
    pub no_reconnect: bool,
    pub ping_only: bool,
    pub count: u64,
    pub interval_ms: u64,
    pub interactive: bool,
}

/// 远控桌面会话的强类型启动规格。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSessionSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_ca_cert: Option<PathBuf>,
    pub key_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default)]
    pub enable_n0_discovery: bool,
    pub max_width: u16,
    pub fps: u8,
    pub bitrate_kbps: u32,
    pub monitor: usize,
    #[serde(default)]
    pub view_only: bool,
    pub enable_clipboard: bool,
    pub enable_audio: bool,
    pub auto_reconnect: bool,
    pub max_screenshots_mb: u64,
    #[serde(default = "default_true")]
    pub auto_aspect_snap: bool,
    #[serde(default = "default_scale_filter")]
    pub scale_filter: String,
    #[serde(default)]
    pub match_host_display_mode: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_remote_resolution: Option<String>,
}

impl RemoteSessionSpec {
    pub fn has_target(&self) -> bool {
        self.ticket.is_some() || self.peer_id.is_some()
    }

    pub fn parsed_relay_url(&self) -> Result<Option<RelayUrl>> {
        match self
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Ok(Some(raw.parse::<RelayUrl>().context("中继地址格式无效")?)),
            None => Ok(None),
        }
    }

    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string(self).context("failed to serialize RemoteSessionSpec")
    }

    pub fn from_json(raw: &str) -> Result<Self> {
        let mut spec: Self =
            serde_json::from_str(raw).context("failed to parse RemoteSessionSpec JSON")?;
        spec.fps = clamp_fps(spec.fps);
        spec.max_screenshots_mb = clamp_screenshots_mb(spec.max_screenshots_mb);
        let _ = spec.parsed_relay_url()?;
        Ok(spec)
    }
}

/// 单次文件传输 CLI 任务规格。
#[derive(Debug, Clone)]
pub struct FileTransferJob {
    pub ticket: Option<String>,
    pub peer_id: Option<String>,
    pub relay_url: Option<RelayUrl>,
    pub relay_ca_cert: Option<PathBuf>,
    pub key_path: PathBuf,
    pub access_token: Option<String>,
    pub enable_n0_discovery: bool,
    pub action: FileTransferAction,
}

#[derive(Debug, Clone)]
pub enum FileTransferAction {
    List,
    Push {
        local_path: PathBuf,
        remote_name: Option<String>,
    },
    Pull {
        remote_name: String,
        out: Option<PathBuf>,
    },
}

/// 单次网络连通性与打洞诊断任务规格。
#[derive(Debug, Clone)]
pub struct DiagnosticJob {
    pub ticket: Option<String>,
    pub peer_id: Option<String>,
    pub relay_url: Option<RelayUrl>,
    pub relay_ca_cert: Option<PathBuf>,
    pub key_path: PathBuf,
    pub access_token: Option<String>,
    pub enable_n0_discovery: bool,
    pub mode: DiagnosticMode,
}

#[derive(Debug, Clone)]
pub enum DiagnosticMode {
    Ping { count: u64, interval_ms: u64 },
    Interactive,
}

/// 统一配置解析后的运行时上下文。
#[derive(Debug, Clone)]
pub struct ResolvedRuntime {
    pub relay_url: Option<RelayUrl>,
    pub relay_ca_cert: Option<PathBuf>,
    pub key_path: PathBuf,
    pub host_enabled: bool,
    pub host: HostRuntimeConfig,
    pub session: RemoteSessionSpec,
    pub file_transfer: Option<FileTransferJob>,
    pub diagnostic: Option<DiagnosticJob>,
    pub storage_policy: StoragePolicy,
}
