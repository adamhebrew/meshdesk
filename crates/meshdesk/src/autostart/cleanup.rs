//! 一键彻底卸载与全量残留清理引擎（macOS 优先：进程 -> LaunchAgent -> cfprefsd -> 缓存/日志/临时/自定义路径 -> .app -> TCC）。

use std::path::{Component, Path, PathBuf};

use anyhow::Result;
#[cfg(target_os = "windows")]
use meshdesk_transport::config::{system_data_dir, user_data_dir};
use meshdesk_transport::config::{AppConfig, default_data_dir, resolve_config_path};

#[cfg(target_os = "macos")]
use super::app_bundle::stop_other_macos_processes;
use super::app_bundle::{detect_installed_app_target, schedule_app_self_uninstall};
use super::uninstall_autostart;

#[cfg(target_os = "macos")]
use super::{MACOS_BUNDLE_ID, MACOS_LABEL};
#[cfg(target_os = "windows")]
use super::{WINDOWS_SERVICE_NAME, WINDOWS_TASK_NAME};

/// 允许安全删除的 MeshDesk 专属目录或文件名白名单（严格拦截误删用户主目录或系统目录）。
const SAFE_BASENAMES: &[&str] = &[
    "MeshDesk",
    "meshdesk",
    "com.meshdesk.remote",
    "com.meshdesk.remote.plist",
    "com.meshdesk.remote.savedState",
    "MeshDesk.app",
    "meshdesk.toml",
    "meshdesk.key",
    "meshdesk-shared",
];

/// 严格路径安全守卫：禁止根目录、用户主目录、路径穿越 (`..`)、符号链接及非 MeshDesk 专属条目。
pub(crate) fn is_safe_cleanup_path(path: &Path, home: Option<&Path>) -> bool {
    if path.as_os_str().is_empty() || path.parent().is_none() {
        return false;
    }
    if let Some(h) = home
        && path == h
    {
        return false;
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return false;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    SAFE_BASENAMES
        .iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
}

/// 枚举 macOS 用户主目录下的全部 MeshDesk 标准数据、缓存、偏好、状态与日志路径。
pub(crate) fn macos_user_cleanup_paths(home: &Path) -> Vec<PathBuf> {
    let lib = home.join("Library");
    vec![
        lib.join("Application Support").join("MeshDesk"),
        lib.join("Application Support").join("com.meshdesk.remote"),
        lib.join("Caches").join("com.meshdesk.remote"),
        lib.join("Caches").join("MeshDesk"),
        lib.join("Caches").join("meshdesk"),
        lib.join("Preferences").join("com.meshdesk.remote.plist"),
        lib.join("Saved Application State")
            .join("com.meshdesk.remote.savedState"),
        lib.join("HTTPStorages").join("com.meshdesk.remote"),
        lib.join("WebKit").join("com.meshdesk.remote"),
        lib.join("Logs").join("meshdesk"),
        lib.join("Logs").join("MeshDesk"),
    ]
}

/// 清理指定目录下以 `meshdesk`（忽略大小写）开头的普通文件或非符号链接目录（用于临时目录与崩溃报告）。
pub(crate) fn remove_prefixed_entries(dir: &Path, prefix: &str) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let lower_prefix = prefix.to_ascii_lowercase();
    let mut removed = 0usize;
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.to_ascii_lowercase().starts_with(&lower_prefix) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let res = if meta.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if res.is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 在删除 `meshdesk.toml` 前解析其中自定义配置的 `key_path` 与 `transfer_dir`（仍受安全白名单约束）。
fn extract_custom_config_targets(cfg_path: &Path) -> Vec<PathBuf> {
    let Ok(raw) = std::fs::read_to_string(cfg_path) else {
        return Vec::new();
    };
    let Ok(cfg) = toml::from_str::<AppConfig>(&raw) else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    for p in [
        cfg.key_path.as_ref(),
        cfg.host.key_path.as_ref(),
        cfg.client.key_path.as_ref(),
        cfg.host.transfer_dir.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if p.is_absolute() {
            targets.push(p.clone());
        }
    }
    targets
}

pub(crate) fn remove_safe_path(path: &Path, home: Option<&Path>) -> bool {
    if !is_safe_cleanup_path(path, home) {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.is_dir() {
        std::fs::remove_dir_all(path).is_ok()
    } else {
        std::fs::remove_file(path).is_ok()
    }
}

/// 列出「一键卸载并完全清理」将要移除的全部项目，供桌面端二次确认展示。
pub fn describe_uninstall_targets(config_path: Option<&Path>) -> Vec<String> {
    let mut items = Vec::new();
    #[cfg(target_os = "macos")]
    {
        items.push(format!(
            "停止后台进程并移除开机自启（LaunchAgent: {MACOS_LABEL}）"
        ));
        items.push(format!(
            "清空偏好缓存与系统状态（cfprefsd / {MACOS_BUNDLE_ID}.plist / SavedState / Caches / Logs / DiagnosticReports）"
        ));
        items.push("清空 macOS 钥匙串（Keychain）中托管的私钥与访问口令".to_string());
        items.push(format!(
            "重置 macOS 隐私授权（tccutil reset All {MACOS_BUNDLE_ID}）"
        ));
    }
    #[cfg(target_os = "windows")]
    {
        items.push(format!(
            "Windows 系统服务：{WINDOWS_SERVICE_NAME}（及旧版计划任务 {WINDOWS_TASK_NAME}）"
        ));
        items.push(format!(
            "系统级配置、DPAPI 密钥与私钥目录：{}",
            system_data_dir().display()
        ));
    }

    let data_dir = default_data_dir();
    items.push(format!(
        "应用数据目录（配置、私钥、设备簿、共享文件、截图）：{}",
        data_dir.display()
    ));

    if let Some(cfg) = config_path
        && !cfg.starts_with(&data_dir)
        && cfg.file_name().and_then(|n| n.to_str()) == Some("meshdesk.toml")
    {
        items.push(format!("自定义配置文件：{}", cfg.display()));
    }

    if let Some(app_target) = detect_installed_app_target() {
        items.push(format!("已安装的应用程序本体：{app_target}"));
    } else {
        items.push("退出当前运行中的 MeshDesk 进程（便携版主程序可手动删除）".to_string());
    }
    items
}

/// 一键彻底卸载并完全清理：
/// 1. 停止其他后台 `meshdesk` 进程并卸载开机自启服务；
/// 2. 预解析 `meshdesk.toml` 自定义安全路径，清除偏好缓存（macOS `defaults delete` + `cfprefsd`）；
/// 3. 删除所有配置、私钥、设备簿、共享目录、缓存、日志、崩溃报告与临时文件；
/// 4. macOS 自动重置 TCC 隐私权限，并移除全部已安装的 `MeshDesk.app` / 拉起 Windows 静默卸载器。
pub fn uninstall_and_clean_all(config_path: Option<&Path>) -> Result<String> {
    let mut cleaned = Vec::new();
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    let resolved_cfg = resolve_config_path(config_path);
    let custom_targets = extract_custom_config_targets(&resolved_cfg);

    #[cfg(target_os = "macos")]
    stop_other_macos_processes();

    if uninstall_autostart().is_ok() {
        cleaned.push("已停止并移除开机后台自启".to_string());
    }

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("defaults")
            .args(["delete", MACOS_BUNDLE_ID])
            .output();
        if let Some(home) = home_dir.as_deref() {
            let mut removed_count = 0usize;
            for path in macos_user_cleanup_paths(home) {
                if remove_safe_path(&path, Some(home)) {
                    removed_count += 1;
                }
            }
            let diag_dir = home.join("Library").join("Logs").join("DiagnosticReports");
            removed_count += remove_prefixed_entries(&diag_dir, "meshdesk");
            if removed_count > 0 {
                cleaned.push(format!("已清理 macOS 数据/缓存/偏好/日志共 {removed_count} 项"));
            }
        }
        let mut tmp_removed = remove_prefixed_entries(&std::env::temp_dir(), "meshdesk");
        let slash_tmp = Path::new("/tmp");
        if std::env::temp_dir() != slash_tmp {
            tmp_removed += remove_prefixed_entries(slash_tmp, "meshdesk");
        }
        if tmp_removed > 0 {
            cleaned.push(format!("已清理临时文件 {tmp_removed} 项"));
        }
        if std::process::Command::new("tccutil")
            .args(["reset", "All", MACOS_BUNDLE_ID])
            .output()
            .is_ok_and(|o| o.status.success())
        {
            cleaned.push(format!("已重置 macOS TCC 隐私授权 ({MACOS_BUNDLE_ID})"));
        }
    }

    let data_dir = default_data_dir();
    let purged_secrets = meshdesk_transport::keystore::purge_keystore_for_uninstall(&resolved_cfg, &data_dir);
    if purged_secrets > 0 {
        cleaned.push(format!("已清理系统密钥库凭证 {purged_secrets} 项"));
    }
    if remove_safe_path(&data_dir, home_dir.as_deref()) {
        cleaned.push(format!("已清理数据目录 {}", data_dir.display()));
    }

    #[cfg(target_os = "windows")]
    {
        let sys_dir = system_data_dir();
        if sys_dir != data_dir && remove_safe_path(&sys_dir, home_dir.as_deref()) {
            cleaned.push(format!("已清理系统目录 {}", sys_dir.display()));
        }
        let usr_dir = user_data_dir();
        if usr_dir != data_dir && usr_dir != sys_dir && remove_safe_path(&usr_dir, home_dir.as_deref()) {
            cleaned.push(format!("已清理用户目录 {}", usr_dir.display()));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.is_empty()
        {
            let local_dir = PathBuf::from(local).join("MeshDesk");
            if local_dir != data_dir
                && local_dir != usr_dir
                && remove_safe_path(&local_dir, home_dir.as_deref())
            {
                cleaned.push(format!("已清理本地缓存 {}", local_dir.display()));
            }
        }
        let tmp_removed = remove_prefixed_entries(&std::env::temp_dir(), "meshdesk");
        if tmp_removed > 0 {
            cleaned.push(format!("已清理临时文件 {tmp_removed} 项"));
        }
    }

    for custom in custom_targets {
        if remove_safe_path(&custom, home_dir.as_deref()) {
            cleaned.push(format!("已清理自定义路径 {}", custom.display()));
        }
    }

    if let Some(cfg) = config_path
        && remove_safe_path(cfg, home_dir.as_deref())
    {
        cleaned.push(format!("已删除配置文件 {}", cfg.display()));
    }

    if let Some(note) = schedule_app_self_uninstall(home_dir.as_deref())? {
        cleaned.push(note);
    }

    let summary = if cleaned.is_empty() {
        "已完成清理，程序即将退出。".to_string()
    } else {
        cleaned.join("；")
    };
    println!("{summary}");
    Ok(summary)
}

#[cfg(test)]
#[path = "cleanup_test.rs"]
mod tests;
