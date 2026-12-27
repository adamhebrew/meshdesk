//! 平台应用包探测、残余进程停止与延迟自卸载辅助模块（macOS `.app` / Windows Inno Setup）。

use std::path::Path;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::path::PathBuf;

use anyhow::Result;

#[cfg(target_os = "macos")]
use super::cleanup::remove_safe_path;
#[cfg(target_os = "windows")]
use super::CREATE_NO_WINDOW;

#[cfg(target_os = "macos")]
pub(crate) fn stop_other_macos_processes() {
    let my_pid = std::process::id().to_string();
    let Ok(out) = std::process::Command::new("pgrep")
        .args(["-x", "meshdesk"])
        .output()
    else {
        return;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let pid = line.trim();
        if !pid.is_empty() && pid != my_pid {
            let _ = std::process::Command::new("kill")
                .args(["-TERM", pid])
                .output();
        }
    }
}

#[cfg(target_os = "macos")]
fn detect_macos_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    if app_dir
        .file_name()?
        .to_str()?
        .eq_ignore_ascii_case("MeshDesk.app")
    {
        Some(app_dir.to_path_buf())
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
fn detect_windows_uninstaller() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let unins = dir.join("unins000.exe");
    if unins.is_file() { Some(unins) } else { None }
}

pub(crate) fn detect_installed_app_target() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let mut bundles = Vec::new();
        if let Some(cur) = detect_macos_app_bundle() {
            bundles.push(cur);
        }
        let sys_app = PathBuf::from("/Applications/MeshDesk.app");
        if sys_app.exists() && !bundles.contains(&sys_app) {
            bundles.push(sys_app);
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let user_app = home.join("Applications").join("MeshDesk.app");
            if user_app.exists() && !bundles.contains(&user_app) {
                bundles.push(user_app);
            }
        }
        if bundles.is_empty() {
            None
        } else {
            Some(
                bundles
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("，"),
            )
        }
    }
    #[cfg(target_os = "windows")]
    {
        detect_windows_uninstaller().map(|p| {
            format!(
                "{}（调用安装程序静默卸载并清理快捷方式与注册表）",
                p.parent()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default()
            )
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

pub(crate) fn schedule_app_self_uninstall(home: Option<&Path>) -> Result<Option<String>> {
    #[cfg(target_os = "macos")]
    {
        use anyhow::Context;
        let current_bundle = detect_macos_app_bundle();
        let mut removed = Vec::new();

        let mut extra_bundles = vec![PathBuf::from("/Applications/MeshDesk.app")];
        if let Some(h) = home {
            extra_bundles.push(h.join("Applications").join("MeshDesk.app"));
        }
        for app in extra_bundles {
            if current_bundle.as_ref() != Some(&app) && remove_safe_path(&app, home) {
                removed.push(format!("已移除应用包 {}", app.display()));
            }
        }

        if let Some(bundle) = current_bundle {
            std::process::Command::new("/bin/sh")
                .args(["-c", "sleep 1; rm -rf \"$1\"", "_"])
                .arg(&bundle)
                .spawn()
                .with_context(|| format!("failed to schedule removal of {}", bundle.display()))?;
            removed.push(format!("已调度移除当前应用包 {}", bundle.display()));
        }

        if removed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(removed.join("；")))
        }
    }

    #[cfg(target_os = "windows")]
    {
        use anyhow::Context;
        use std::os::windows::process::CommandExt;
        let _ = home;
        if let Some(unins) = detect_windows_uninstaller() {
            let cmd = format!(
                "ping 127.0.0.1 -n 2 >nul & start \"\" \"{}\" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART",
                unins.display()
            );
            std::process::Command::new("cmd.exe")
                .args(["/C", &cmd])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .context("failed to launch Windows uninstaller")?;
            return Ok(Some("已拉起 Windows 静默卸载程序移除本体与快捷方式".to_string()));
        }
        Ok(None)
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = home;
        Ok(None)
    }
}
