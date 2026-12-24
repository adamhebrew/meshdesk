use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// `drift.toml` 统一配置结构：
/// - 顶层字段为公共配置（同时作用于本机被控服务与主控连接）；
/// - `[host]` 与 `[client]` 中的同名字段可按需覆盖顶层默认值。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default)]
    pub host: HostProfile,
    #[serde(default)]
    pub client: ClientProfile,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<PathBuf>,
    #[serde(default)]
    pub allow_peers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_transfer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_input: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClientProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reconnect: Option<bool>,
}

/// 解析配置文件目标路径（未指定 `--config` 时默认为当前目录 `./drift.toml`）。
pub fn resolve_config_path(explicit_path: Option<&Path>) -> PathBuf {
    match explicit_path {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from("drift.toml"),
    }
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

/// 将统一配置序列化为可读 TOML 并持久化写入目标路径。
pub fn save_app_config(path: &Path, cfg: &AppConfig) -> Result<String> {
    let body = toml::to_string_pretty(cfg).context("failed to serialize drift config to TOML")?;
    let rendered = format!(
        "# drift 统一配置文件（由 Web 控制台或手动维护，命令行参数优先级高于本文件）\n\n{body}"
    );
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config dir {}", parent.display()))?;
    }
    std::fs::write(path, &rendered)
        .with_context(|| format!("failed to write config file {}", path.display()))?;
    tracing::info!(path = %path.display(), "saved drift config file");
    Ok(rendered)
}
