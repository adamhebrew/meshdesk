use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

/// `drift.toml` 统一配置结构：
/// - 顶层字段为公共配置（同时作用于本机被控服务与主控连接）；
/// - `[host]` 与 `[client]` 中的同名字段可按需覆盖顶层默认值。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AppConfig {
    pub relay_url: Option<String>,
    pub key_path: Option<PathBuf>,
    pub access_token: Option<String>,
    #[serde(default)]
    pub host: HostProfile,
    #[serde(default)]
    pub client: ClientProfile,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HostProfile {
    pub enabled: Option<bool>,
    pub relay_url: Option<String>,
    pub key_path: Option<PathBuf>,
    #[serde(default)]
    pub allow_peers: Vec<String>,
    pub access_token: Option<String>,
    pub transfer_dir: Option<PathBuf>,
    pub file_transfer: Option<bool>,
    pub monitor: Option<usize>,
    pub bitrate_kbps: Option<u32>,
    pub allow_input: Option<bool>,
    pub clipboard: Option<bool>,
    pub audio: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ClientProfile {
    pub relay_url: Option<String>,
    pub peer_id: Option<String>,
    pub key_path: Option<PathBuf>,
    pub access_token: Option<String>,
    pub max_width: Option<u16>,
    pub fps: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    pub monitor: Option<usize>,
    pub view_only: Option<bool>,
    pub clipboard: Option<bool>,
    pub audio: Option<bool>,
    pub auto_reconnect: Option<bool>,
}

/// 加载配置文件：
/// - 显式指定 `--config <path>` 时文件必须存在且合法；
/// - 未指定时自动尝试读取当前目录 `./drift.toml`，不存在则返回空默认配置。
pub fn load_app_config(explicit_path: Option<&Path>) -> Result<AppConfig> {
    let path = match explicit_path {
        Some(p) => p.to_path_buf(),
        None => {
            let default_path = PathBuf::from("drift.toml");
            if !default_path.exists() {
                return Ok(AppConfig::default());
            }
            default_path
        }
    };

    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read config file {}", path.display()))?;
    let cfg: AppConfig = toml::from_str(&raw)
        .with_context(|| format!("failed to parse TOML config {}", path.display()))?;
    tracing::info!(path = %path.display(), "loaded drift config file");
    Ok(cfg)
}
