//! 跨平台按需 4K 独占虚拟屏管理器（Phase 3：macOS `CGVirtualDisplay` + Windows `MttVDD` + 崩溃自愈）。
//!
//! - 低分辨率物理屏（如 1080p / 720p 或无头主机）按需拉起 4K@60Hz 虚拟屏；
//! - 默认启用独占模式（熄灭/脱离物理屏），通过 `WouldBlackout` 安全守卫严禁在虚拟屏未就绪时脱离物理屏；
//! - 切换前以临时文件 + rename 原子写入 `virtual_display_restore.json`；
//! - 会话断开或线程 `Drop` 时自动销毁虚拟屏并还原物理屏；进程异常崩溃后下次启动自动自愈恢复；
//! - Linux 或未安装 Windows 虚拟屏驱动环境自动返回 `Unavailable`，安全降级至物理屏零中断。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use meshdesk_proto::{VIDEO_CAP_EXCLUSIVE_VIRTUAL_DISPLAY, VIDEO_CAP_VIRTUAL_DISPLAY_4K};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::input::MonitorBounds;

const RESTORE_JOURNAL_FILE: &str = "virtual_display_restore.json";

/// 按需虚拟屏规格（默认 3840x2160 @ 60Hz 独占模式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualDisplaySpec {
    pub width: u16,
    pub height: u16,
    pub refresh_hz: u16,
    pub exclusive: bool,
}

impl Default for VirtualDisplaySpec {
    fn default() -> Self {
        Self {
            width: 3840,
            height: 2160,
            refresh_hz: 60,
            exclusive: true,
        }
    }
}

impl VirtualDisplaySpec {
    /// 将请求参数钳制到安全偶数分辨率与刷新率边界（1280x720..=3840x2160, 30..=120Hz）。
    pub fn sanitized(self) -> Self {
        let w = (self.width.clamp(1280, 3840) / 2) * 2;
        let h = (self.height.clamp(720, 2160) / 2) * 2;
        let hz = self.refresh_hz.clamp(30, 120);
        Self {
            width: w,
            height: h,
            refresh_hz: hz,
            exclusive: self.exclusive,
        }
    }
}

/// 当前宿主机虚拟屏能力探测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualDisplayCapabilities {
    pub supported: bool,
    pub exclusive_supported: bool,
    pub driver_name: &'static str,
    pub reason: Option<String>,
}

impl VirtualDisplayCapabilities {
    /// 转换为可并入 `StreamInfo.video_caps` 的能力位掩码。
    pub const fn to_video_caps_mask(&self) -> u32 {
        let mut mask = 0u32;
        if self.supported {
            mask |= VIDEO_CAP_VIRTUAL_DISPLAY_4K;
        }
        if self.supported && self.exclusive_supported {
            mask |= VIDEO_CAP_EXCLUSIVE_VIRTUAL_DISPLAY;
        }
        mask
    }
}

/// 虚拟屏激活/关闭执行结果。
#[derive(Debug, Clone, PartialEq)]
pub enum VirtualDisplayOutcome {
    Activated {
        bounds: MonitorBounds,
        exclusive_applied: bool,
    },
    Deactivated,
    Unavailable {
        reason: String,
    },
}

/// 独占模式黑屏防线校验：确保待保留的拓扑中至少包含 1 条已激活的虚拟屏路径，严禁“全屏脱离导致黑屏”。
pub fn validate_exclusive_switch(
    total_active_paths: usize,
    active_virtual_paths: usize,
) -> Result<()> {
    if total_active_paths == 0 || active_virtual_paths == 0 {
        bail!(
            "would blackout: refusing to detach physical displays because no active virtual display path was verified (total={total_active_paths}, virtual={active_virtual_paths})"
        );
    }
    Ok(())
}

/// 单个物理屏在切换前的坐标记录（用于 macOS 崩溃自愈恢复）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPhysicalDisplayOrigin {
    pub display_id: u32,
    pub origin_x: i32,
    pub origin_y: i32,
}

/// 原子持久化恢复日志（`virtual_display_restore.json`），用于异常断电/强杀后的开机自愈。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualDisplayRestoreJournal {
    pub platform: String,
    pub created_at_unix_s: u64,
    pub exclusive_mode: bool,
    pub saved_origins: Vec<SavedPhysicalDisplayOrigin>,
}

impl VirtualDisplayRestoreJournal {
    pub fn new(platform: &str, exclusive_mode: bool, saved_origins: Vec<SavedPhysicalDisplayOrigin>) -> Self {
        let now_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self {
            platform: platform.to_string(),
            created_at_unix_s: now_s,
            exclusive_mode,
            saved_origins,
        }
    }
}

pub(crate) fn journal_path(data_dir: &Path) -> PathBuf {
    data_dir.join(RESTORE_JOURNAL_FILE)
}

/// 原子写入恢复日志（先写 `.tmp` 再 `rename`，防止写一半崩溃损坏）。
pub fn write_restore_journal(data_dir: &Path, journal: &VirtualDisplayRestoreJournal) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let target = journal_path(data_dir);
    let tmp = data_dir.join(format!("{RESTORE_JOURNAL_FILE}.tmp"));
    let bytes = serde_json::to_vec_pretty(journal)?;
    std::fs::write(&tmp, bytes)?;
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&target);
        std::fs::rename(&tmp, &target).map_err(|_| err)?;
    }
    Ok(())
}

pub fn read_restore_journal(data_dir: &Path) -> Option<VirtualDisplayRestoreJournal> {
    let bytes = std::fs::read(journal_path(data_dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn clear_restore_journal(data_dir: &Path) {
    let _ = std::fs::remove_file(journal_path(data_dir));
}

/// 探测当前宿主机是否支持按需 4K 独占虚拟屏。
pub fn detect_virtual_display_capabilities() -> VirtualDisplayCapabilities {
    #[cfg(target_os = "macos")]
    {
        crate::virtual_display_macos::detect_macos_capabilities()
    }
    #[cfg(target_os = "windows")]
    {
        crate::virtual_display_win::detect_windows_capabilities()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        VirtualDisplayCapabilities {
            supported: false,
            exclusive_supported: false,
            driver_name: "unsupported",
            reason: Some("当前平台暂未启用 4K 虚拟屏，已自动保持物理屏采图".to_string()),
        }
    }
}

/// 启动自愈入口：若检测到上次异常退出残留的 `virtual_display_restore.json`，立即还原物理屏并清理日志。
pub fn recover_stale_virtual_display(data_dir: &Path) -> bool {
    let Some(journal) = read_restore_journal(data_dir) else {
        return false;
    };
    warn!(
        platform = %journal.platform,
        exclusive = journal.exclusive_mode,
        origins = journal.saved_origins.len(),
        "detected stale virtual display restore journal; recovering physical displays"
    );
    #[cfg(target_os = "macos")]
    {
        crate::virtual_display_macos::recover_from_journal(&journal);
    }
    #[cfg(target_os = "windows")]
    {
        crate::virtual_display_win::recover_from_journal(&journal);
    }
    clear_restore_journal(data_dir);
    true
}

enum PlatformHandle {
    #[cfg(target_os = "macos")]
    Macos(crate::virtual_display_macos::MacosVirtualDisplayHandle),
    #[cfg(target_os = "windows")]
    Windows(crate::virtual_display_win::WindowsVirtualDisplayHandle),
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[allow(dead_code)]
    Unsupported,
}

/// RAII 虚拟屏生命周期守卫：会话断开、切换显示器或线程异常退出时通过 `Drop` 自动恢复物理屏。
pub struct VirtualDisplayGuard {
    data_dir: PathBuf,
    handle: Option<PlatformHandle>,
    active_bounds: Option<MonitorBounds>,
    active_spec: Option<VirtualDisplaySpec>,
}

impl VirtualDisplayGuard {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            handle: None,
            active_bounds: None,
            active_spec: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.handle.is_some()
    }

    pub fn active_bounds(&self) -> Option<MonitorBounds> {
        self.active_bounds
    }

    /// 按需启用（或按新规格重建）4K 虚拟屏；若当前平台/驱动不可用则返回 `Unavailable` 而不报错中断会话。
    pub fn activate(&mut self, spec: VirtualDisplaySpec) -> Result<VirtualDisplayOutcome> {
        let spec = spec.sanitized();
        if self.active_spec == Some(spec)
            && let Some(bounds) = self.active_bounds
        {
            return Ok(VirtualDisplayOutcome::Activated {
                bounds,
                exclusive_applied: spec.exclusive,
            });
        }
        if self.handle.is_some() {
            let _ = self.deactivate();
        }

        #[cfg(target_os = "macos")]
        {
            match crate::virtual_display_macos::activate_macos(spec, &self.data_dir)? {
                crate::virtual_display_macos::MacosActivateResult::Activated {
                    handle,
                    bounds,
                    exclusive_applied,
                } => {
                    info!(?bounds, exclusive_applied, "activated macOS 4K virtual display");
                    self.handle = Some(PlatformHandle::Macos(handle));
                    self.active_bounds = Some(bounds);
                    self.active_spec = Some(spec);
                    Ok(VirtualDisplayOutcome::Activated {
                        bounds,
                        exclusive_applied,
                    })
                }
                crate::virtual_display_macos::MacosActivateResult::Unavailable(reason) => {
                    Ok(VirtualDisplayOutcome::Unavailable { reason })
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            match crate::virtual_display_win::activate_windows(spec, &self.data_dir)? {
                crate::virtual_display_win::WinActivateResult::Activated {
                    handle,
                    bounds,
                    exclusive_applied,
                } => {
                    info!(?bounds, exclusive_applied, "activated Windows MttVDD 4K virtual display");
                    self.handle = Some(PlatformHandle::Windows(handle));
                    self.active_bounds = Some(bounds);
                    self.active_spec = Some(spec);
                    Ok(VirtualDisplayOutcome::Activated {
                        bounds,
                        exclusive_applied,
                    })
                }
                crate::virtual_display_win::WinActivateResult::Unavailable(reason) => {
                    Ok(VirtualDisplayOutcome::Unavailable { reason })
                }
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = spec;
            let caps = detect_virtual_display_capabilities();
            Ok(VirtualDisplayOutcome::Unavailable {
                reason: caps
                    .reason
                    .unwrap_or_else(|| "当前平台不支持 4K 虚拟屏".to_string()),
            })
        }
    }

    /// 主动关闭虚拟屏并恢复物理显示器布局；返回 `true` 表示确实执行了恢复。
    pub fn deactivate(&mut self) -> bool {
        let Some(handle) = self.handle.take() else {
            return false;
        };
        self.active_bounds = None;
        self.active_spec = None;
        match handle {
            #[cfg(target_os = "macos")]
            PlatformHandle::Macos(h) => {
                crate::virtual_display_macos::deactivate_macos(h);
            }
            #[cfg(target_os = "windows")]
            PlatformHandle::Windows(h) => {
                crate::virtual_display_win::deactivate_windows(h);
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            PlatformHandle::Unsupported => {}
        }
        clear_restore_journal(&self.data_dir);
        info!("deactivated 4K virtual display and restored physical displays");
        true
    }
}

impl Drop for VirtualDisplayGuard {
    fn drop(&mut self) {
        let _ = self.deactivate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_display_spec_clamps_to_even_4k_bounds() {
        let def = VirtualDisplaySpec::default();
        assert_eq!((def.width, def.height, def.refresh_hz, def.exclusive), (3840, 2160, 60, true));

        let weird = VirtualDisplaySpec {
            width: 9999,
            height: 501,
            refresh_hz: 240,
            exclusive: false,
        }
        .sanitized();
        assert_eq!((weird.width, weird.height, weird.refresh_hz), (3840, 720, 120));
        assert_eq!(weird.width % 2, 0);
        assert_eq!(weird.height % 2, 0);
    }

    #[test]
    fn exclusive_switch_rejects_blackout_when_virtual_path_missing() {
        assert!(validate_exclusive_switch(0, 0).is_err());
        assert!(validate_exclusive_switch(2, 0).is_err());
        assert!(validate_exclusive_switch(1, 1).is_ok());
        assert!(validate_exclusive_switch(2, 1).is_ok());
    }

    #[test]
    fn restore_journal_atomic_roundtrip_and_startup_recovery() {
        let dir = std::env::temp_dir().join(format!(
            "meshdesk-vdd-journal-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!recover_stale_virtual_display(&dir));

        let journal = VirtualDisplayRestoreJournal::new(
            std::env::consts::OS,
            true,
            vec![SavedPhysicalDisplayOrigin {
                display_id: 42,
                origin_x: 0,
                origin_y: 0,
            }],
        );
        write_restore_journal(&dir, &journal).expect("write journal");
        let loaded = read_restore_journal(&dir).expect("read journal");
        assert_eq!(loaded, journal);

        // 模拟异常崩溃后启动自愈：应读取并清除残留日志
        assert!(recover_stale_virtual_display(&dir));
        assert!(read_restore_journal(&dir).is_none());
        assert!(!recover_stale_virtual_display(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn virtual_4k_coordinate_mapping_subpixel_accuracy() {
        // 1) Windows / 非 HiDPI 4K 虚拟屏 (3840x2160)
        let win_4k = MonitorBounds {
            origin_x: 0,
            origin_y: 0,
            width: 3840,
            height: 2160,
            scale_factor: 1.0,
        };
        // 2) macOS HiDPI 2x 4K 虚拟屏 (逻辑 1920x1080 @ 2.0x = 物理 3840x2160)
        let mac_4k_hidpi = MonitorBounds {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 2.0,
        };
        for bounds in [win_4k, mac_4k_hidpi] {
            for (nx, ny) in [(0.0f32, 0.0f32), (0.25, 0.75), (0.5, 0.5), (1.0, 1.0)] {
                let (px, py) = bounds.map_normalized_to_abs(nx, ny);
                let expected_x = bounds.origin_x as f32 + nx * (bounds.width.saturating_sub(1)) as f32;
                let expected_y = bounds.origin_y as f32 + ny * (bounds.height.saturating_sub(1)) as f32;
                assert!((px as f32 - expected_x).abs() < 1.0, "x drift >= 1px");
                assert!((py as f32 - expected_y).abs() < 1.0, "y drift >= 1px");
            }
        }
    }

    #[test]
    fn capabilities_bitmask_reflects_support_flags() {
        let unsupported = VirtualDisplayCapabilities {
            supported: false,
            exclusive_supported: false,
            driver_name: "unsupported",
            reason: Some("none".to_string()),
        };
        assert_eq!(unsupported.to_video_caps_mask(), 0);

        let full = VirtualDisplayCapabilities {
            supported: true,
            exclusive_supported: true,
            driver_name: "MttVDD",
            reason: None,
        };
        assert_eq!(
            full.to_video_caps_mask(),
            VIDEO_CAP_VIRTUAL_DISPLAY_4K | VIDEO_CAP_EXCLUSIVE_VIRTUAL_DISPLAY
        );
    }

    #[test]
    fn guard_drop_and_deactivate_are_idempotent_on_any_platform() {
        let dir = std::env::temp_dir().join(format!(
            "meshdesk-vdd-guard-{}",
            std::process::id()
        ));
        let mut guard = VirtualDisplayGuard::new(dir.clone());
        assert!(!guard.is_active());
        assert!(!guard.deactivate());
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
