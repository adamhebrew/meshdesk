use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Serialize;

#[cfg(target_os = "windows")]
const WINDOWS_TASK_NAME: &str = "DriftHostAutoStart";

#[cfg(target_os = "macos")]
const MACOS_LABEL: &str = "com.drift.host";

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
    let work_dir = std::env::current_dir()
        .ok()
        .or_else(|| exe.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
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

#[cfg(target_os = "windows")]
fn ps_escape(s: &str) -> String {
    s.replace('\'', "''")
}

#[cfg(target_os = "windows")]
fn install_windows(
    exe: &std::path::Path,
    work_dir: &std::path::Path,
    config_path: Option<&std::path::Path>,
) -> Result<()> {
    use std::process::Command;

    let log_dir = work_dir.join("logs");
    std::fs::create_dir_all(&log_dir)
        .with_context(|| format!("failed to create log dir {}", log_dir.display()))?;

    let log_file = log_dir.join("drift-host.log");
    let bat_path = log_dir.join("run-drift-host.cmd");
    let vbs_path = log_dir.join("run-drift-host-hidden.vbs");

    let mut cmd_line = format!("\"{}\" --host-only", exe.display());
    if let Some(cfg) = config_path {
        cmd_line.push_str(&format!(" --config \"{}\"", cfg.display()));
    }

    let bat_content = format!(
        "@echo off\r\ncd /d \"{}\"\r\n{} >> \"{}\" 2>&1\r\n",
        work_dir.display(),
        cmd_line,
        log_file.display()
    );
    std::fs::write(&bat_path, bat_content)
        .with_context(|| format!("failed to write {}", bat_path.display()))?;

    let vbs_content = format!(
        "Set WshShell = CreateObject(\"WScript.Shell\")\r\nWshShell.CurrentDirectory = \"{}\"\r\nWshShell.Run \"\"\"{}\"\"\", 0, False\r\n",
        work_dir.display(),
        bat_path.display()
    );
    std::fs::write(&vbs_path, vbs_content)
        .with_context(|| format!("failed to write {}", vbs_path.display()))?;

    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         $Action = New-ScheduledTaskAction -Execute 'wscript.exe' -Argument '\"{}\"' -WorkingDirectory '{}'; \
         $Trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME; \
         $Principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Highest; \
         $Settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) -MultipleInstances IgnoreNew; \
         Register-ScheduledTask -TaskName '{}' -Action $Action -Trigger $Trigger -Principal $Principal -Settings $Settings -Description 'drift unified remote desktop host autostart' -Force | Out-Null; \
         Start-ScheduledTask -TaskName '{}'",
        ps_escape(&vbs_path.display().to_string()),
        ps_escape(&work_dir.display().to_string()),
        WINDOWS_TASK_NAME,
        WINDOWS_TASK_NAME
    );

    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &script])
        .output()
        .context("failed to execute powershell.exe")?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "注册 Windows 后台自启任务失败（请确认以【管理员身份】运行）：\n{}",
            stderr.trim()
        );
    }

    println!("============================================================");
    println!("drift Windows 后台自启已安装并启动！");
    println!("任务名称 : {WINDOWS_TASK_NAME}");
    println!("启动命令 : {cmd_line}");
    println!("工作目录 : {}", work_dir.display());
    println!("日志文件 : {}", log_file.display());
    println!("查询状态 : {} --autostart-status", exe.display());
    println!("卸载自启 : {} --uninstall-autostart", exe.display());
    println!("============================================================");
    Ok(())
}

#[cfg(target_os = "windows")]
fn uninstall_windows() -> Result<()> {
    use std::process::Command;

    let script = format!(
        "$ErrorActionPreference = 'SilentlyContinue'; \
         Stop-ScheduledTask -TaskName '{0}'; \
         Unregister-ScheduledTask -TaskName '{0}' -Confirm:$false",
        WINDOWS_TASK_NAME
    );

    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &script])
        .output()
        .context("failed to execute powershell.exe")?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("卸载 Windows 后台自启失败：\n{}", stderr.trim());
    }

    if let Ok(work_dir) = std::env::current_dir() {
        let _ = std::fs::remove_file(work_dir.join("logs").join("run-drift-host-hidden.vbs"));
        let _ = std::fs::remove_file(work_dir.join("logs").join("run-drift-host.cmd"));
    }

    println!("已停止并移除 Windows 后台自启任务：{WINDOWS_TASK_NAME}");
    Ok(())
}

#[cfg(target_os = "windows")]
fn query_status_windows() -> Result<AutostartStatusInfo> {
    use std::process::Command;

    let script = format!(
        "$t = Get-ScheduledTask -TaskName '{}' -ErrorAction SilentlyContinue; \
         if ($null -eq $t) {{ Write-Output 'NOT_INSTALLED' }} else {{ Write-Output ('INSTALLED|' + $t.State) }}",
        WINDOWS_TASK_NAME
    );

    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &script])
        .output()
        .context("failed to execute powershell.exe")?;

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
    let log_dir = home_dir.join("Library").join("Logs").join("drift");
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

    let _ = Command::new("xattr")
        .args(["-d", "com.apple.quarantine"])
        .arg(exe)
        .output();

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

    let out_log = log_dir.join("drift-host.out.log");
    let err_log = log_dir.join("drift-host.err.log");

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

    println!("============================================================");
    println!("drift macOS 后台自启（LaunchAgent）已安装并启动！");
    println!("服务标签 : {MACOS_LABEL}");
    println!("配置文件 : {}", plist_path.display());
    println!("工作目录 : {}", work_dir.display());
    println!("输出日志 : {}", out_log.display());
    println!("错误日志 : {}", err_log.display());
    println!("权限提示 : 请在 系统设置 -> 隐私与安全性 中为本程序开启【屏幕录制】与【辅助功能】");
    println!("============================================================");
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
