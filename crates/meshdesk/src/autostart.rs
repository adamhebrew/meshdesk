use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use meshdesk_transport::config::default_data_dir;
use serde::Serialize;

#[cfg(target_os = "windows")]
const WINDOWS_TASK_NAME: &str = "MeshDeskHostAutoStart";

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(target_os = "macos")]
const MACOS_LABEL: &str = "com.meshdesk.host";

/// 结构化开机后台自启状态（供 CLI 与内置 Web 控制台共用）。
#[derive(Debug, Clone, Serialize)]
pub struct AutostartStatusInfo {
    pub supported: bool,
    pub installed: bool,
    pub running: bool,
    pub state: String,
    pub detail: String,
}

/// 安装并立即启动开机后台自启（以 `--host-only` 在交互式图形会话静默运行）。
pub fn install_autostart(config_path: Option<&PathBuf>) -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve current executable path")?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let work_dir = default_data_dir();
    let _ = std::fs::create_dir_all(&work_dir);
    let abs_config = config_path.map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()));

    #[cfg(target_os = "windows")]
    {
        install_windows(&exe, &work_dir, abs_config.as_deref())
    }
    #[cfg(target_os = "macos")]
    {
        install_macos(&exe, &work_dir, abs_config.as_deref())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (exe, work_dir, abs_config);
        bail!("built-in autostart is only supported on Windows and macOS");
    }
}

/// 停止并卸载开机后台自启。
pub fn uninstall_autostart() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        uninstall_windows()
    }
    #[cfg(target_os = "macos")]
    {
        uninstall_macos()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        bail!("built-in autostart is only supported on Windows and macOS");
    }
}

/// 查询结构化的开机后台自启状态。
pub fn query_autostart_status() -> Result<AutostartStatusInfo> {
    #[cfg(target_os = "windows")]
    {
        query_status_windows()
    }
    #[cfg(target_os = "macos")]
    {
        query_status_macos()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Ok(AutostartStatusInfo {
            supported: false,
            installed: false,
            running: false,
            state: "不支持".to_string(),
            detail: "内置自启仅支持 Windows 与 macOS".to_string(),
        })
    }
}

/// 查询当前开机后台自启安装与运行状态（CLI 输出）。
pub fn autostart_status() -> Result<()> {
    let info = query_autostart_status()?;
    println!("后台自启状态：{}", info.state);
    if !info.detail.is_empty() {
        println!("{}", info.detail);
    }
    Ok(())
}

/// 列出「一键卸载并完全清理」将要移除的全部项目，供桌面端二次确认展示。
pub fn describe_uninstall_targets(config_path: Option<&std::path::Path>) -> Vec<String> {
    let mut items = Vec::new();
    #[cfg(target_os = "macos")]
    {
        items.push(format!("开机后台自启服务（LaunchAgent: {MACOS_LABEL}）"));
        if let Ok((_, log_dir)) = macos_paths() {
            items.push(format!("后台运行日志目录：{}", log_dir.display()));
        }
    }
    #[cfg(target_os = "windows")]
    {
        items.push(format!("开机后台自启计划任务：{WINDOWS_TASK_NAME}"));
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
/// 1. 停止并移除开机后台自启服务；
/// 2. 删除所有配置、私钥、设备簿、共享目录、截图与后台日志；
/// 3. 触发移除已安装的应用程序本体（macOS `.app` 或 Windows Inno Setup 静默卸载器）。
pub fn uninstall_and_clean_all(config_path: Option<&std::path::Path>) -> Result<String> {
    let mut cleaned = Vec::new();

    // 1) 停止并移除开机后台自启（未安装时忽略错误）
    if uninstall_autostart().is_ok() {
        cleaned.push("已停止并移除开机后台自启".to_string());
    }

    // 2) 安全删除标准应用数据目录（强制校验目录名为 MeshDesk / meshdesk，杜绝误删）
    let data_dir = default_data_dir();
    if is_safe_meshdesk_dir(&data_dir) && data_dir.exists() {
        let _ = std::fs::remove_dir_all(&data_dir);
        cleaned.push(format!("已清理数据目录 {}", data_dir.display()));
    }

    // 3) 平台专属残留目录清理
    #[cfg(target_os = "macos")]
    if let Ok((_, log_dir)) = macos_paths()
        && is_safe_meshdesk_dir(&log_dir)
        && log_dir.exists()
    {
        let _ = std::fs::remove_dir_all(&log_dir);
        cleaned.push(format!("已清理日志目录 {}", log_dir.display()));
    }

    #[cfg(target_os = "windows")]
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.is_empty()
    {
        let local_dir = PathBuf::from(local).join("MeshDesk");
        if local_dir != data_dir && is_safe_meshdesk_dir(&local_dir) && local_dir.exists() {
            let _ = std::fs::remove_dir_all(&local_dir);
            cleaned.push(format!("已清理本地缓存 {}", local_dir.display()));
        }
    }

    // 4) 若指定了外部自定义 meshdesk.toml，一并移除
    if let Some(cfg) = config_path
        && cfg.is_file()
        && cfg.file_name().and_then(|n| n.to_str()) == Some("meshdesk.toml")
    {
        let _ = std::fs::remove_file(cfg);
        cleaned.push(format!("已删除配置文件 {}", cfg.display()));
    }

    // 5) 调度延迟卸载应用程序本体（当前进程退出后自动完成移除）
    if let Some(note) = schedule_app_self_uninstall()? {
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

fn is_safe_meshdesk_dir(path: &std::path::Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("MeshDesk" | "meshdesk")
    )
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
    let name = app_dir.file_name()?.to_str()?;
    if name.eq_ignore_ascii_case("MeshDesk.app") {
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
    if unins.is_file() {
        Some(unins)
    } else {
        None
    }
}

fn detect_installed_app_target() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        return detect_macos_app_bundle().map(|p| p.display().to_string());
    }
    #[cfg(target_os = "windows")]
    {
        return detect_windows_uninstaller().map(|p| {
            format!(
                "{}（调用安装程序静默卸载并清理快捷方式与注册表）",
                p.parent().map(|d| d.display().to_string()).unwrap_or_default()
            )
        });
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

fn schedule_app_self_uninstall() -> Result<Option<String>> {
    #[cfg(target_os = "macos")]
    {
        if let Some(bundle) = detect_macos_app_bundle() {
            std::process::Command::new("/bin/sh")
                .args(["-c", "sleep 1; rm -rf \"$1\"", "_"])
                .arg(&bundle)
                .spawn()
                .with_context(|| format!("failed to schedule removal of {}", bundle.display()))?;
            return Ok(Some(format!("已调度移除应用包 {}", bundle.display())));
        }
        return Ok(None);
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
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
        return Ok(None);
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Ok(None)
    }
}

#[cfg(target_os = "windows")]
fn ps_escape(s: &str) -> String {
    s.replace('\'', "''")
}

#[cfg(target_os = "windows")]
fn run_powershell(script: &str) -> Result<std::process::Output> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("failed to execute powershell.exe")
}

#[cfg(target_os = "windows")]
fn install_windows(
    exe: &std::path::Path,
    work_dir: &std::path::Path,
    config_path: Option<&std::path::Path>,
) -> Result<()> {
    let log_dir = work_dir.join("logs");
    std::fs::create_dir_all(&log_dir)
        .with_context(|| format!("failed to create log dir {}", log_dir.display()))?;

    let mut args = String::from("--host-only");
    if let Some(cfg) = config_path {
        args.push_str(&format!(" --config \"{}\"", cfg.display()));
    }

    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         $Action = New-ScheduledTaskAction -Execute '{}' -Argument '{}' -WorkingDirectory '{}'; \
         $Trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME; \
         $Principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Highest; \
         $Settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -MultipleInstances IgnoreNew; \
         Register-ScheduledTask -TaskName '{}' -Action $Action -Trigger $Trigger -Principal $Principal -Settings $Settings -Description 'MeshDesk remote desktop host autostart' -Force | Out-Null; \
         Start-ScheduledTask -TaskName '{}'",
        ps_escape(&exe.display().to_string()),
        ps_escape(&args),
        ps_escape(&work_dir.display().to_string()),
        WINDOWS_TASK_NAME,
        WINDOWS_TASK_NAME
    );

    let out = run_powershell(&script)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "注册 Windows 后台自启任务失败（请确认以【管理员身份】运行 MeshDesk）：\n{}",
            stderr.trim()
        );
    }

    println!("Windows 后台自启已安装并启动：{WINDOWS_TASK_NAME}");
    Ok(())
}

#[cfg(target_os = "windows")]
fn uninstall_windows() -> Result<()> {
    let script = format!(
        "$ErrorActionPreference = 'SilentlyContinue'; \
         Stop-ScheduledTask -TaskName '{0}'; \
         Unregister-ScheduledTask -TaskName '{0}' -Confirm:$false",
        WINDOWS_TASK_NAME
    );

    let out = run_powershell(&script)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("卸载 Windows 后台自启失败：\n{}", stderr.trim());
    }

    println!("已停止并移除 Windows 后台自启任务：{WINDOWS_TASK_NAME}");
    Ok(())
}

#[cfg(target_os = "windows")]
fn query_status_windows() -> Result<AutostartStatusInfo> {
    let script = format!(
        "$t = Get-ScheduledTask -TaskName '{}' -ErrorAction SilentlyContinue; \
         if ($null -eq $t) {{ Write-Output 'NOT_INSTALLED' }} else {{ Write-Output ('INSTALLED|' + $t.State) }}",
        WINDOWS_TASK_NAME
    );

    let out = run_powershell(&script)?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text == "NOT_INSTALLED" || text.is_empty() {
        Ok(AutostartStatusInfo {
            supported: true,
            installed: false,
            running: false,
            state: "未安装".to_string(),
            detail: format!("计划任务 {WINDOWS_TASK_NAME} 尚未注册"),
        })
    } else {
        let raw_state = text.strip_prefix("INSTALLED|").unwrap_or(&text);
        let running = raw_state.eq_ignore_ascii_case("Running");
        Ok(AutostartStatusInfo {
            supported: true,
            installed: true,
            running,
            state: format!("已安装 ({raw_state})"),
            detail: format!("Windows 计划任务：{WINDOWS_TASK_NAME}"),
        })
    }
}

#[cfg(target_os = "macos")]
fn macos_uid() -> Result<String> {
    let out = std::process::Command::new("id")
        .arg("-u")
        .output()
        .context("failed to run `id -u`")?;
    if !out.status.success() {
        bail!("failed to determine current user UID");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(target_os = "macos")]
fn macos_paths() -> Result<(PathBuf, PathBuf)> {
    let home = std::env::var("HOME").context("HOME environment variable is not set")?;
    let home_dir = PathBuf::from(home);
    let plist_path = home_dir
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{MACOS_LABEL}.plist"));
    let log_dir = home_dir.join("Library").join("Logs").join("meshdesk");
    Ok((plist_path, log_dir))
}

#[cfg(target_os = "macos")]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(target_os = "macos")]
fn install_macos(
    exe: &std::path::Path,
    work_dir: &std::path::Path,
    config_path: Option<&std::path::Path>,
) -> Result<()> {
    use std::process::Command;

    let (plist_path, log_dir) = macos_paths()?;
    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::create_dir_all(&log_dir)?;

    let mut args_xml = format!(
        "        <string>{}</string>\n        <string>--host-only</string>\n",
        xml_escape(&exe.display().to_string())
    );
    if let Some(cfg) = config_path {
        args_xml.push_str(&format!(
            "        <string>--config</string>\n        <string>{}</string>\n",
            xml_escape(&cfg.display().to_string())
        ));
    }

    let out_log = log_dir.join("meshdesk-host.out.log");
    let err_log = log_dir.join("meshdesk-host.err.log");

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{args_xml}    </array>
    <key>WorkingDirectory</key>
    <string>{work_dir}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>5</integer>
    <key>StandardOutPath</key>
    <string>{out_log}</string>
    <key>StandardErrorPath</key>
    <string>{err_log}</string>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
        label = MACOS_LABEL,
        args_xml = args_xml,
        work_dir = xml_escape(&work_dir.display().to_string()),
        out_log = xml_escape(&out_log.display().to_string()),
        err_log = xml_escape(&err_log.display().to_string()),
    );

    std::fs::write(&plist_path, plist)
        .with_context(|| format!("failed to write {}", plist_path.display()))?;

    let uid = macos_uid()?;
    let domain = format!("gui/{uid}");
    let _ = Command::new("launchctl")
        .args(["bootout", &domain])
        .arg(&plist_path)
        .output();

    let boot = Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(&plist_path)
        .output()
        .context("failed to run launchctl bootstrap")?;
    if !boot.status.success() {
        let stderr = String::from_utf8_lossy(&boot.stderr);
        bail!("launchctl bootstrap failed: {}", stderr.trim());
    }

    let _ = Command::new("launchctl")
        .args(["kickstart", "-k", &format!("{domain}/{MACOS_LABEL}")])
        .output();

    println!("macOS 后台自启（LaunchAgent）已安装并启动：{MACOS_LABEL}");
    Ok(())
}

#[cfg(target_os = "macos")]
fn uninstall_macos() -> Result<()> {
    use std::process::Command;

    let (plist_path, _) = macos_paths()?;
    let uid = macos_uid()?;
    let domain = format!("gui/{uid}");

    let _ = Command::new("launchctl")
        .args(["bootout", &domain])
        .arg(&plist_path)
        .output();
    if plist_path.exists() {
        std::fs::remove_file(&plist_path)
            .with_context(|| format!("failed to remove {}", plist_path.display()))?;
    }

    println!("已停止并移除 macOS 后台自启（LaunchAgent）：{MACOS_LABEL}");
    Ok(())
}

#[cfg(target_os = "macos")]
fn query_status_macos() -> Result<AutostartStatusInfo> {
    use std::process::Command;

    let (plist_path, log_dir) = macos_paths()?;
    if !plist_path.exists() {
        return Ok(AutostartStatusInfo {
            supported: true,
            installed: false,
            running: false,
            state: "未安装".to_string(),
            detail: format!("LaunchAgent ({MACOS_LABEL}) 尚未安装"),
        });
    }

    let uid = macos_uid()?;
    let target = format!("gui/{uid}/{MACOS_LABEL}");
    let out = Command::new("launchctl")
        .args(["print", &target])
        .output()
        .context("failed to run launchctl print")?;

    let running = out.status.success();
    Ok(AutostartStatusInfo {
        supported: true,
        installed: true,
        running,
        state: if running {
            "已安装并运行中".to_string()
        } else {
            "已安装但未加载".to_string()
        },
        detail: format!(
            "Plist: {} | 日志: {}",
            plist_path.display(),
            log_dir.display()
        ),
    })
}
