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

/// 返回操作系统标准的 Drift 用户可写数据目录（适用于安装到 `/Applications/Drift.app` 或 `Program Files\Drift` 后的运行场景）：
/// - macOS: `~/Library/Application Support/Drift`
/// - Windows: `%APPDATA%\Drift`（回退 `%LOCALAPPDATA%\Drift`）
/// - 其他 Unix: `$XDG_CONFIG_HOME/drift` 或 `~/.config/drift`
pub fn default_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Drift");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.is_empty()
        {
            return PathBuf::from(appdata).join("Drift");
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.is_empty()
        {
            return PathBuf::from(local).join("Drift");
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("drift");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home).join(".config").join("drift");
        }
    }
    PathBuf::from(".")
}

/// 将相对路径解析到应用数据目录（绝对路径原样保留）。
/// 若当前工作目录下已存在同名文件（兼容便携 CLI 运行方式），则优先使用当前目录路径。
pub fn resolve_data_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if path.exists() {
        return path.to_path_buf();
    }
    default_data_dir().join(path)
}

/// 解析配置文件目标路径：
/// 1. 显式传入 `--config <path>` 时直接使用；
/// 2. 当前工作目录存在 `./drift.toml` 时优先使用（兼容便携模式）；
/// 3. 否则使用操作系统标准可写数据目录下的 `drift.toml`。
pub fn resolve_config_path(explicit_path: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit_path {
        return p.to_path_buf();
    }
    let cwd_cfg = PathBuf::from("drift.toml");
    if cwd_cfg.exists() {
        return cwd_cfg;
    }
    default_data_dir().join("drift.toml")
}

/// 加载配置文件：
/// - 显式指定 `--config <path>` 时文件必须存在且合法；
/// - 未指定时依次检查 `./drift.toml` 与标准数据目录 `drift.toml`，均不存在则返回空默认配置。
pub fn load_app_config(explicit_path: Option<&Path>) -> Result<AppConfig> {
    let path = resolve_config_path(explicit_path);
    if explicit_path.is_none() && !path.exists() {
        return Ok(AppConfig::default());
    }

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
