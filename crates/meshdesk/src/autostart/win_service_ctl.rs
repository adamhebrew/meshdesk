//! Windows 系统服务注册、卸载、状态查询、`%ProgramData%\MeshDesk` ACL 锁定与 `SoftwareSASGeneration` 策略管理。

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
#[cfg(target_os = "windows")]
use std::path::Path;
#[cfg(target_os = "windows")]
use std::process::Command;
#[cfg(target_os = "windows")]
use std::time::Duration;

#[cfg(target_os = "windows")]
use anyhow::{Context, Result, bail};
#[cfg(target_os = "windows")]
use meshdesk_transport::config::{
    migrate_user_data_to_system_dir, system_data_dir, user_data_dir,
};

#[cfg(target_os = "windows")]
use super::win_service::{WINDOWS_SERVICE_NAME, build_service_bin_path};
#[cfg(target_os = "windows")]
use super::{AutostartStatusInfo, CREATE_NO_WINDOW, WINDOWS_TASK_NAME};

#[cfg(target_os = "windows")]
fn run_hidden(program: &str, args: &[&str]) -> Result<std::process::Output> {
    Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .with_context(|| format!("failed to execute {program}"))
}

/// 锁定 `%ProgramData%\MeshDesk` ACL：移除继承，仅允许 `SYSTEM` (`S-1-5-18`) 与 `Administrators` (`S-1-5-32-544`) 完全控制。
/// 失败时返回明确错误并中止安装，杜绝 ACL 未生效时向系统目录写入私钥或口令。
#[cfg(target_os = "windows")]
fn lock_system_dir_acl(sys_dir: &Path) -> Result<()> {
    let dir_str = sys_dir.display().to_string();
    let out = run_hidden(
        "icacls.exe",
        &[
            &dir_str,
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "/grant:r",
            "*S-1-5-32-544:(OI)(CI)F",
        ],
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        bail!(
            "锁定系统目录 ACL 失败（{dir_str}）：{}{}",
            stdout.trim(),
            stderr.trim()
        );
    }
    Ok(())
}

/// 启用 Windows `SoftwareSASGeneration = 1` 策略，允许 LocalSystem 服务调用 `SendSAS(FALSE)`。
#[cfg(target_os = "windows")]
fn enable_software_sas_policy() {
    match run_hidden(
        "reg.exe",
        &[
            "add",
            r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System",
            "/v",
            "SoftwareSASGeneration",
            "/t",
            "REG_DWORD",
            "/d",
            "1",
            "/f",
        ],
    ) {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            eprintln!(
                "[warn] 写入 SoftwareSASGeneration 失败：{}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(err) => {
            eprintln!("[warn] 调用 reg.exe 写入 SoftwareSASGeneration 失败：{err}");
        }
    }
}

#[cfg(target_os = "windows")]
fn remove_legacy_scheduled_task() {
    let _ = run_hidden("schtasks.exe", &["/Delete", "/TN", WINDOWS_TASK_NAME, "/F"]);
}

#[cfg(target_os = "windows")]
pub(crate) fn install_windows_service(exe: &Path, explicit_config: Option<&Path>) -> Result<()> {
    let sys_dir = system_data_dir();
    // 严格先建目录并锁定 ACL，确认仅 SYSTEM/Administrators 可访问后再迁移私钥与配置（消除 TOCTOU）
    std::fs::create_dir_all(sys_dir.join("logs"))
        .with_context(|| format!("failed to create system dir {}", sys_dir.display()))?;
    lock_system_dir_acl(&sys_dir)?;
    let migrated = migrate_user_data_to_system_dir(&user_data_dir(), &sys_dir)?;
    enable_software_sas_policy();
    remove_legacy_scheduled_task();

    let effective_cfg = explicit_config
        .map(Path::to_path_buf)
        .unwrap_or_else(|| sys_dir.join("meshdesk.toml"));
    let bin_path = build_service_bin_path(exe, Some(&effective_cfg));

    let _ = run_hidden("sc.exe", &["stop", WINDOWS_SERVICE_NAME]);
    std::thread::sleep(Duration::from_millis(400));
    let _ = run_hidden("sc.exe", &["delete", WINDOWS_SERVICE_NAME]);
    std::thread::sleep(Duration::from_millis(300));

    let bin_arg = format!("binPath= {bin_path}");
    let create = run_hidden(
        "sc.exe",
        &[
            "create",
            WINDOWS_SERVICE_NAME,
            &bin_arg,
            "start=",
            "auto",
            "obj=",
            "LocalSystem",
            "DisplayName=",
            "MeshDesk Remote Desktop Host Service",
        ],
    )?;
    if !create.status.success() {
        let err = String::from_utf8_lossy(&create.stderr);
        let out = String::from_utf8_lossy(&create.stdout);
        bail!(
            "注册 Windows 系统服务失败（请确认以【管理员身份】运行 MeshDesk）：\n{}{}",
            out.trim(),
            err.trim()
        );
    }

    let _ = run_hidden(
        "sc.exe",
        &[
            "description",
            WINDOWS_SERVICE_NAME,
            "MeshDesk 无人值守远控系统服务（支持开机未登录、锁屏、UAC 安全桌面与 Ctrl+Alt+Del）",
        ],
    );
    let _ = run_hidden(
        "sc.exe",
        &[
            "failure",
            WINDOWS_SERVICE_NAME,
            "reset=",
            "86400",
            "actions=",
            "restart/5000/restart/5000/restart/10000",
        ],
    );

    let start = run_hidden("sc.exe", &["start", WINDOWS_SERVICE_NAME])?;
    if !start.status.success() {
        let out = String::from_utf8_lossy(&start.stdout);
        let err = String::from_utf8_lossy(&start.stderr);
        bail!("启动 Windows 系统服务失败：\n{}{}", out.trim(), err.trim());
    }

    if !migrated.is_empty() {
        println!(
            "已迁移原有配置/私钥至系统目录 {}：{}",
            sys_dir.display(),
            migrated.join(", ")
        );
    }
    println!(
        "Windows 系统服务已安装并启动：{WINDOWS_SERVICE_NAME}（配置目录：{}）",
        sys_dir.display()
    );
    Ok(())
}

#[cfg(target_os = "windows")]
pub(crate) fn uninstall_windows_service() -> Result<()> {
    let _ = run_hidden("sc.exe", &["stop", WINDOWS_SERVICE_NAME]);
    std::thread::sleep(Duration::from_millis(500));
    let _ = run_hidden("sc.exe", &["delete", WINDOWS_SERVICE_NAME]);
    remove_legacy_scheduled_task();
    println!("已停止并移除 Windows 系统服务：{WINDOWS_SERVICE_NAME}");
    Ok(())
}

#[cfg(target_os = "windows")]
pub(crate) fn query_windows_service_status() -> Result<AutostartStatusInfo> {
    let out = run_hidden("sc.exe", &["query", WINDOWS_SERVICE_NAME])?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || text.contains("1060") {
        return Ok(AutostartStatusInfo {
            supported: true,
            installed: false,
            running: false,
            state: "未安装".to_string(),
            detail: format!("Windows 系统服务 {WINDOWS_SERVICE_NAME} 尚未注册"),
        });
    }
    let running = text.contains("RUNNING");
    let state = if running {
        "已安装 (Running / LocalSystem)".to_string()
    } else {
        "已安装 (Stopped)".to_string()
    };
    Ok(AutostartStatusInfo {
        supported: true,
        installed: true,
        running,
        state,
        detail: format!(
            "Windows 系统服务：{WINDOWS_SERVICE_NAME}（支持开机登录/锁屏/UAC/SAS，目录：{}）",
            system_data_dir().display()
        ),
    })
}
