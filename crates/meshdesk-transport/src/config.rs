use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// 默认单次上传文件上限（256 MiB）。
pub const DEFAULT_MAX_UPLOAD_FILE_MB: u64 = 256;

/// 默认共享目录总磁盘配额（1024 MiB = 1 GiB）。
pub const DEFAULT_MAX_TRANSFER_DIR_MB: u64 = 1024;

/// 默认本地截图目录总磁盘配额（100 MiB）。
pub const DEFAULT_MAX_SCREENSHOTS_MB: u64 = 100;

/// 默认单个日志文件上限（5 MiB）。
pub const DEFAULT_MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// 设备簿最多保存的远端设备数量上限（防止配置文件无限膨胀）。
pub const MAX_SAVED_DEVICES: usize = 128;

/// 设备簿中保存的远端设备条目。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDevice {
    pub name: String,
    pub peer_id: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub last_connected_unix: u64,
}

/// `meshdesk.toml` 统一配置结构：
/// - 顶层字段为公共配置（同时作用于本机被控服务与主控连接）；
/// - `[host]` 与 `[client]` 中的同名字段可按需覆盖顶层默认值；
/// - `[[devices]]` 为端侧设备簿（支持别名、分组、置顶与最近连接记录）。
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<SavedDevice>,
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
    pub max_upload_file_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_transfer_dir_mb: Option<u64>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_screenshots_mb: Option<u64>,
}

/// 返回操作系统标准的 MeshDesk 用户可写数据目录（适用于安装到 `/Applications/MeshDesk.app` 或 `Program Files\MeshDesk` 后的运行场景）：
/// - macOS: `~/Library/Application Support/MeshDesk`
/// - Windows: `%APPDATA%\MeshDesk`（回退 `%LOCALAPPDATA%\MeshDesk`）
/// - 其他 Unix: `$XDG_CONFIG_HOME/meshdesk` 或 `~/.config/meshdesk`
pub fn default_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("MeshDesk");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.is_empty()
        {
            return PathBuf::from(appdata).join("MeshDesk");
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.is_empty()
        {
            return PathBuf::from(local).join("MeshDesk");
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("meshdesk");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home).join(".config").join("meshdesk");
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
/// 2. 当前工作目录存在 `./meshdesk.toml` 时优先使用（兼容便携模式）；
/// 3. 否则使用操作系统标准可写数据目录下的 `meshdesk.toml`。
pub fn resolve_config_path(explicit_path: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit_path {
        return p.to_path_buf();
    }
    let cwd_cfg = PathBuf::from("meshdesk.toml");
    if cwd_cfg.exists() {
        return cwd_cfg;
    }
    default_data_dir().join("meshdesk.toml")
}

/// 加载配置文件：
/// - 显式指定 `--config <path>` 时文件必须存在且合法；
/// - 未指定时依次检查 `./meshdesk.toml` 与标准数据目录 `meshdesk.toml`，均不存在则返回空默认配置。
pub fn load_app_config(explicit_path: Option<&Path>) -> Result<AppConfig> {
    let path = resolve_config_path(explicit_path);
    if explicit_path.is_none() && !path.exists() {
        return Ok(AppConfig::default());
    }

    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read config file {}", path.display()))?;
    let cfg: AppConfig = toml::from_str(&raw)
        .with_context(|| format!("failed to parse TOML config {}", path.display()))?;
    tracing::info!(path = %path.display(), "loaded meshdesk config file");
    Ok(cfg)
}

/// 将统一配置序列化为可读 TOML 并持久化写入目标路径。
pub fn save_app_config(path: &Path, cfg: &AppConfig) -> Result<String> {
    let body = toml::to_string_pretty(cfg).context("failed to serialize meshdesk config to TOML")?;
    let rendered = format!(
        "# meshdesk 统一配置文件（由桌面控制台或手动维护，命令行参数优先级高于本文件）\n\n{body}"
    );
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config dir {}", parent.display()))?;
    }
    std::fs::write(path, &rendered)
        .with_context(|| format!("failed to write config file {}", path.display()))?;
    tracing::info!(path = %path.display(), "saved meshdesk config file");
    Ok(rendered)
}

/// 统计单层目录中常规文件的总字节数。
pub fn dir_total_bytes(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.flatten() {
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// 清理超过指定时长（如 1 小时）的残留 `.meshdesk.part` 临时分片文件，避免异常中断堆积磁盘。
pub fn cleanup_stale_part_files(dir: &Path, max_age: Duration) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in rd.flatten() {
        let path = entry.path();
        let is_part = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".meshdesk.part"));
        if !is_part {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= max_age);
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// 按总字节配额与最大文件数自动清理最旧文件（用于 `screenshots/` 磁盘配额治理）。
pub fn prune_dir_to_budget(dir: &Path, suffix: &str, max_bytes: u64, max_files: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total = 0u64;
    for entry in rd.flatten() {
        let path = entry.path();
        let matched = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(suffix));
        if !matched {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let len = meta.len();
            total = total.saturating_add(len);
            items.push((mtime, len, path));
        }
    }

    if total <= max_bytes && items.len() <= max_files {
        return;
    }

    // 最旧的排在前面优先清理
    items.sort_by_key(|(mtime, _, _)| *mtime);
    let mut remaining_files = items.len();
    for (_, len, path) in items {
        if total <= max_bytes && remaining_files <= max_files {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
            remaining_files = remaining_files.saturating_sub(1);
        }
    }
}

/// 严格限制后台自启日志体积：超过 `max_file_bytes` 时截断保留最近 256 KiB。
pub fn truncate_oversized_logs(log_dir: &Path, max_file_bytes: u64) {
    let Ok(rd) = std::fs::read_dir(log_dir) else {
        return;
    };
    const KEEP_TAIL: usize = 256 * 1024;
    for entry in rd.flatten() {
        let path = entry.path();
        let is_log = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".log"));
        if !is_log {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
            && meta.len() > max_file_bytes
        {
            if let Ok(bytes) = std::fs::read(&path) {
                let start = bytes.len().saturating_sub(KEEP_TAIL);
                let _ = std::fs::write(&path, &bytes[start..]);
            }
        }
    }
}
