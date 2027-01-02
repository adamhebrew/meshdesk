use std::path::{Path, PathBuf};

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
    pub relay_ca_cert: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec_backend: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattended_access: Option<bool>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_aspect_snap: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_host_display_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_remote_resolution: Option<String>,
}

/// 返回操作系统级的 MeshDesk 共享数据目录（用于 Windows LocalSystem 服务及跨登录会话共享私钥/配置）：
/// - Windows: `%PROGRAMDATA%\MeshDesk`（回退 `C:\ProgramData\MeshDesk`）
/// - macOS: `/Library/Application Support/MeshDesk`
/// - 其他 Unix: `/var/lib/meshdesk`
pub fn system_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(pd) = std::env::var("PROGRAMDATA") && !pd.is_empty() {
            return PathBuf::from(pd).join("MeshDesk");
        }
        PathBuf::from(r"C:\ProgramData\MeshDesk")
    }
    #[cfg(target_os = "macos")]
    { PathBuf::from("/Library/Application Support/MeshDesk") }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    { PathBuf::from("/var/lib/meshdesk") }
}

/// 返回当前用户专属的 MeshDesk 数据目录（不考虑系统服务重定向）。
pub fn user_data_dir() -> PathBuf {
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

/// 判断当前进程是否运行在系统级服务模式（如 Windows LocalSystem 服务 / 控制台会话代理）。
pub fn is_system_service_mode() -> bool {
    let env_enabled = std::env::var("MESHDESK_SYSTEM_MODE")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    #[cfg(target_os = "windows")]
    {
        env_enabled
            || std::env::var("USERNAME")
                .is_ok_and(|u| u.eq_ignore_ascii_case("SYSTEM") || u.ends_with('$'))
            || std::env::var("APPDATA")
                .is_ok_and(|p| p.to_ascii_lowercase().contains(r"\systemprofile\"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        env_enabled
    }
}

/// 返回操作系统标准的 MeshDesk 可写数据目录：
/// - Windows 下若运行于系统服务模式或 `%ProgramData%\MeshDesk\meshdesk.toml` 已存在，统一使用 `%ProgramData%\MeshDesk`；
/// - 其余场景使用当前用户标准数据目录。
pub fn default_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let sys_dir = system_data_dir();
        if is_system_service_mode() || sys_dir.join("meshdesk.toml").exists() {
            return sys_dir;
        }
    }
    user_data_dir()
}

/// 幂等迁移旧用户目录中的核心身份与配置（`meshdesk.toml`、`meshdesk.key`）到系统目录。
/// 已存在的目标文件不会被覆盖，且严格跳过符号链接/重解析点以防本地提权攻击。
pub fn migrate_user_data_to_system_dir(user_dir: &Path, system_dir: &Path) -> Result<Vec<String>> {
    std::fs::create_dir_all(system_dir)
        .with_context(|| format!("failed to create system data dir {}", system_dir.display()))?;
    let mut migrated = Vec::new();
    if user_dir == system_dir || !user_dir.exists() {
        return Ok(migrated);
    }
    for name in ["meshdesk.toml", "meshdesk.key", "meshdesk.key.dpapi"] {
        let src = user_dir.join(name);
        let dst = system_dir.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&src) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            tracing::warn!(path = %src.display(), "skipping symlink or non-regular file during system dir migration");
            continue;
        }
        if !dst.exists() {
            std::fs::copy(&src, &dst).with_context(|| {
                format!("failed to migrate {} to {}", src.display(), dst.display())
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o600));
            }
            migrated.push(name.to_string());
        }
    }
    Ok(migrated)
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

fn hydrate_token_field(config_path: &Path, scope: &str, slot: &mut Option<String>) -> bool {
    let Some(val) = slot.as_deref() else {
        return false;
    };
    if val == crate::keystore::KEYSTORE_TOKEN_SENTINEL {
        *slot = crate::keystore::load_access_token(config_path, scope);
        return false;
    }
    !val.trim().is_empty() && crate::keystore::store_access_token(config_path, scope, val)
}

fn offload_token_field(config_path: &Path, scope: &str, slot: &mut Option<String>) {
    match slot.as_deref() {
        Some(val)
            if !val.trim().is_empty()
                && val != crate::keystore::KEYSTORE_TOKEN_SENTINEL
                && crate::keystore::store_access_token(config_path, scope, val) =>
        {
            *slot = Some(crate::keystore::KEYSTORE_TOKEN_SENTINEL.to_string());
        }
        None => {
            crate::keystore::delete_access_token(config_path, scope);
        }
        _ => {}
    }
}

/// 加载配置文件：
/// - 显式指定 `--config <path>` 时文件必须存在且合法；
/// - 未指定时依次检查 `./meshdesk.toml` 与标准数据目录 `meshdesk.toml`，均不存在则返回空默认配置；
/// - 自动从系统密钥库还原 `__KEYSTORE__` 口令，并将历史明文口令透明迁移至系统密钥库。
pub fn load_app_config(explicit_path: Option<&Path>) -> Result<AppConfig> {
    let path = resolve_config_path(explicit_path);
    if explicit_path.is_none() && !path.exists() {
        return Ok(AppConfig::default());
    }

    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read config file {}", path.display()))?;
    let mut cfg: AppConfig = toml::from_str(&raw)
        .with_context(|| format!("failed to parse TOML config {}", path.display()))?;

    let mut migrated_plaintext = false;
    migrated_plaintext |= hydrate_token_field(&path, "global", &mut cfg.access_token);
    migrated_plaintext |= hydrate_token_field(&path, "host", &mut cfg.host.access_token);
    migrated_plaintext |= hydrate_token_field(&path, "client", &mut cfg.client.access_token);
    if migrated_plaintext {
        let _ = save_app_config(&path, &cfg);
        tracing::info!(path = %path.display(), "migrated plaintext access token into system keystore");
    }

    tracing::info!(path = %path.display(), "loaded meshdesk config file");
    Ok(cfg)
}

/// 将统一配置序列化为可读 TOML 并持久化写入目标路径（口令优先托管至系统密钥库，落盘仅写哨兵）。
pub fn save_app_config(path: &Path, cfg: &AppConfig) -> Result<String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config dir {}", parent.display()))?;
    }

    let mut persisted = cfg.clone();
    offload_token_field(path, "global", &mut persisted.access_token);
    offload_token_field(path, "host", &mut persisted.host.access_token);
    offload_token_field(path, "client", &mut persisted.client.access_token);

    let body =
        toml::to_string_pretty(&persisted).context("failed to serialize meshdesk config to TOML")?;
    let rendered = format!(
        "# meshdesk 统一配置文件（由桌面控制台或手动维护，命令行参数优先级高于本文件）\n\n{body}"
    );
    std::fs::write(path, &rendered)
        .with_context(|| format!("failed to write config file {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        if let Err(err) = std::fs::set_permissions(path, perms) {
            tracing::warn!(path = %path.display(), %err, "failed to chmod 600 on config file");
        }
    }
    tracing::info!(path = %path.display(), "saved meshdesk config file");
    Ok(rendered)
}

/// 零信任默认加固：若本机被控服务未配置任何访问口令且白名单为空，
/// 自动生成 80-bit 高熵随机访问口令并持久化至 `0600` 权限的 `meshdesk.toml`。
/// 返回 `Some(token)` 表示本次新生成了口令。
pub fn ensure_default_host_access_token(
    cfg: &mut AppConfig,
    config_path: &Path,
) -> Result<Option<String>> {
    let has_token = cfg
        .host
        .access_token
        .as_deref()
        .or(cfg.access_token.as_deref())
        .is_some_and(|s| !s.trim().is_empty());
    let has_allowlist = cfg.host.allow_peers.iter().any(|p| !p.trim().is_empty());
    if has_token || has_allowlist {
        return Ok(None);
    }

    let token = crate::identity::generate_access_token();
    cfg.host.access_token = Some(token.clone());
    save_app_config(config_path, cfg)?;
    Ok(Some(token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_default_host_access_token_generates_once_and_sets_permissions() {
        let dir = std::env::temp_dir().join(format!(
            "meshdesk-cfg-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("meshdesk.toml");

        let mut cfg = AppConfig::default();
        let generated = ensure_default_host_access_token(&mut cfg, &cfg_path)
            .unwrap()
            .expect("should generate token when both token and allowlist are empty");
        assert_eq!(generated.len(), 19);
        assert_eq!(cfg.host.access_token.as_deref(), Some(generated.as_str()));

        let second = ensure_default_host_access_token(&mut cfg, &cfg_path).unwrap();
        assert!(second.is_none());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "meshdesk.toml must be 0600 on Unix");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_user_data_to_system_dir_is_idempotent_and_preserves_existing() {
        let base = std::env::temp_dir().join(format!(
            "meshdesk-migrate-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let user_dir = base.join("user");
        let sys_dir = base.join("system");
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::write(user_dir.join("meshdesk.toml"), "access_token = \"old\"\n").unwrap();
        std::fs::write(user_dir.join("meshdesk.key"), b"secret-key-bytes").unwrap();

        let first = migrate_user_data_to_system_dir(&user_dir, &sys_dir).unwrap();
        assert_eq!(first, vec!["meshdesk.toml", "meshdesk.key"]);
        assert_eq!(
            std::fs::read_to_string(sys_dir.join("meshdesk.toml")).unwrap(),
            "access_token = \"old\"\n"
        );
        assert_eq!(
            std::fs::read(sys_dir.join("meshdesk.key")).unwrap(),
            b"secret-key-bytes"
        );

        std::fs::write(sys_dir.join("meshdesk.toml"), "access_token = \"new\"\n").unwrap();
        let second = migrate_user_data_to_system_dir(&user_dir, &sys_dir).unwrap();
        assert!(second.is_empty());
        assert_eq!(
            std::fs::read_to_string(sys_dir.join("meshdesk.toml")).unwrap(),
            "access_token = \"new\"\n"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}


