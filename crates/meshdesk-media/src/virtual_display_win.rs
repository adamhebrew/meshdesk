//! Windows 4K 独占虚拟屏实现（基于随安装包分发的签名 `MttVDD` IddCx 驱动 + Windows CCD 拓扑切换）。
//!
//! - 通过 `\\.\pipe\MTTVirtualDisplayPipe` 与 `MttVDD` 驱动通信创建/移除 4K 虚拟显示器；
//! - 独占模式通过 `QueryDisplayConfig` / `SetDisplayConfig` 仅保留已确认在线的虚拟屏路径，
//!   并在切换前经过 `validate_exclusive_switch` 黑屏防线校验与原子恢复日志落盘；
//! - 断开连接或进程异常退出时自动通过 `SDC_TOPOLOGY_EXTEND` 恢复物理显示器并移除虚拟屏。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{info, warn};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
    QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_TOPOLOGY_EXTEND,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
};

use crate::capture::ScreenCapturer;
use crate::input::MonitorBounds;
use crate::virtual_display::{
    VirtualDisplayCapabilities, VirtualDisplayRestoreJournal, VirtualDisplaySpec,
    validate_exclusive_switch, write_restore_journal,
};

const MTTVDD_PIPE_PATH: &str = r"\\.\pipe\MTTVirtualDisplayPipe";

pub struct WindowsVirtualDisplayHandle {
    exclusive_applied: bool,
}

pub enum WinActivateResult {
    Activated {
        handle: WindowsVirtualDisplayHandle,
        bounds: MonitorBounds,
        exclusive_applied: bool,
    },
    Unavailable(String),
}

fn is_mttvdd_pipe_present() -> bool {
    Path::new(MTTVDD_PIPE_PATH).exists()
}

fn is_mttvdd_driver_staged() -> bool {
    let candidates = [
        r"C:\VirtualDisplayDriver\vdd_settings.xml",
        r"C:\Program Files\MeshDesk\drivers\mttvdd\MttVDD.inf",
    ];
    candidates.iter().any(|p| Path::new(p).exists())
}

/// 探测 Windows 宿主机是否已安装签名 `MttVDD` 虚拟屏驱动。
pub fn detect_windows_capabilities() -> VirtualDisplayCapabilities {
    if is_mttvdd_pipe_present() || is_mttvdd_driver_staged() {
        VirtualDisplayCapabilities {
            supported: true,
            exclusive_supported: true,
            driver_name: "MttVDD",
            reason: None,
        }
    } else {
        VirtualDisplayCapabilities {
            supported: false,
            exclusive_supported: false,
            driver_name: "MttVDD",
            reason: Some("未检测到 MttVDD 4K 虚拟屏驱动，请使用 MeshDesk 安装程序勾选安装虚拟屏驱动".to_string()),
        }
    }
}

fn send_pipe_command(cmd: &str) -> Result<()> {
    let mut pipe = OpenOptions::new().write(true).open(MTTVDD_PIPE_PATH)?;
    pipe.write_all(cmd.as_bytes())?;
    pipe.flush()?;
    Ok(())
}

fn target_friendly_name(path: &DISPLAYCONFIG_PATH_INFO) -> String {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..Default::default()
    };
    let rc = unsafe { DisplayConfigGetDeviceInfo(&mut name.header) };
    if rc != 0 {
        return String::new();
    }
    let len = name
        .monitorFriendlyDeviceName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(name.monitorFriendlyDeviceName.len());
    String::from_utf16_lossy(&name.monitorFriendlyDeviceName[..len])
}

fn is_virtual_target_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("mtt") || lower.contains("virtual") || lower.contains("idd") || lower.contains("hdr")
}

fn query_active_config() -> Option<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    let rc = unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) };
    if rc.0 != 0 || path_count == 0 {
        return None;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    let rc = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    };
    if rc.0 != 0 {
        return None;
    }
    paths.truncate(path_count as usize);
    modes.truncate(mode_count as usize);
    Some((paths, modes))
}

pub fn activate_windows(spec: VirtualDisplaySpec, data_dir: &Path) -> Result<WinActivateResult> {
    if !is_mttvdd_pipe_present() {
        return Ok(WinActivateResult::Unavailable(
            "未检测到运行中的 MttVDD 虚拟屏驱动管道，请确认已在安装程序勾选安装 MttVDD 驱动".to_string(),
        ));
    }

    let before_count = ScreenCapturer::list_monitors().map(|m| m.len()).unwrap_or(0);
    if let Err(err) = send_pipe_command("CREATEMONITOR\n") {
        warn!(%err, "failed to request MttVDD virtual monitor creation");
        return Ok(WinActivateResult::Unavailable(format!("MttVDD 驱动通信失败：{err}")));
    }

    // 等待新虚拟屏被 Windows Display Manager 枚举（最多 2s）
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut found_bounds: Option<MonitorBounds> = None;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(150));
        if let Ok(monitors) = ScreenCapturer::list_monitors() {
            if let Some(v) = monitors.iter().find(|m| is_virtual_target_name(&m.name)) {
                found_bounds = Some(v.bounds());
                break;
            }
            if monitors.len() > before_count
                && let Some(last) = monitors.last()
            {
                found_bounds = Some(last.bounds());
                break;
            }
        }
    }

    let Some(mut bounds) = found_bounds else {
        let _ = send_pipe_command("REMOVEMONITOR\n");
        return Ok(WinActivateResult::Unavailable("等待 MttVDD 虚拟显示器上线超时".to_string()));
    };

    let mut exclusive_applied = false;
    if spec.exclusive
        && let Some((paths, modes)) = query_active_config()
    {
        let virtual_paths: Vec<DISPLAYCONFIG_PATH_INFO> = paths
            .iter()
            .copied()
            .filter(|p| is_virtual_target_name(&target_friendly_name(p)))
            .collect();
        if validate_exclusive_switch(paths.len(), virtual_paths.len()).is_ok() {
            let journal = VirtualDisplayRestoreJournal::new("windows", true, Vec::new());
            let _ = write_restore_journal(data_dir, &journal);
            let flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
            let rc = unsafe { SetDisplayConfig(Some(&virtual_paths), Some(&modes), flags) };
            if rc == 0 {
                exclusive_applied = true;
                std::thread::sleep(Duration::from_millis(200));
                if let Ok(monitors) = ScreenCapturer::list_monitors()
                    && let Some(first) = monitors.first()
                {
                    bounds = first.bounds();
                }
            } else {
                warn!(rc, "SetDisplayConfig exclusive switch failed; keeping extended topology");
            }
        }
    }

    Ok(WinActivateResult::Activated {
        handle: WindowsVirtualDisplayHandle { exclusive_applied },
        bounds,
        exclusive_applied,
    })
}

pub fn deactivate_windows(handle: WindowsVirtualDisplayHandle) {
    if handle.exclusive_applied {
        restore_extended_topology();
    }
    if is_mttvdd_pipe_present() {
        let _ = send_pipe_command("REMOVEMONITOR\n");
    }
}

pub fn recover_from_journal(_journal: &VirtualDisplayRestoreJournal) {
    info!("restoring Windows physical display topology from recovery journal");
    restore_extended_topology();
    if is_mttvdd_pipe_present() {
        let _ = send_pipe_command("REMOVEMONITOR\n");
    }
}

fn restore_extended_topology() {
    let flags = SDC_APPLY | SDC_TOPOLOGY_EXTEND | SDC_ALLOW_CHANGES;
    let rc = unsafe { SetDisplayConfig(None, None, flags) };
    if rc != 0 {
        warn!(rc, "Windows SetDisplayConfig(SDC_TOPOLOGY_EXTEND) returned non-zero");
    }
}
