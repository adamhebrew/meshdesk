//! 被控端原生用户态物理分辨率枚举、智能模式匹配与三层防残留回滚守卫。
//!
//! - **Windows**：通过 `user32` 原生 FFI 调用 `EnumDisplayDevicesW` / `EnumDisplaySettingsExW`
//!   与 `ChangeDisplaySettingsExW`（先 `CDS_TEST` 预检，再以 `CDS_FULLSCREEN` 非持久化应用，
//!   绝不污染注册表）；
//! - **macOS**：通过 `CoreGraphics` / `CoreFoundation` 框架调用 `CGDisplayCopyAllDisplayModes`
//!   （带 `kCGDisplayShowDuplicateLowResolutionModes` 枚举 HiDPI 逻辑模式）与
//!   `CGConfigureDisplayWithDisplayMode(..., kCGConfigureForSession)`；
//! - **Linux / 其他平台**：安全无副作用返回 `NoMatchFallbackEncodeOnly`，优雅回退动态编码分辨率。
//!
//! **三层回滚保障**：
//! 1. `DisplayModeGuard` RAII：`Drop` 时无条件恢复会话开始前的原始模式并清理快照文件；
//! 2. 运行期主动恢复：切屏、主控关闭匹配或发送 `RestoreHostDisplay` 时立即还原；
//! 3. 启动期崩溃自愈：`recover_stale_display_mode` 读取残留 `display_restore.json` 自动还原。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::input::MonitorBounds;

const SNAPSHOT_VERSION: u8 = 1;
const RESTORE_FILENAME: &str = "display_restore.json";

/// 单个显示器模式快照（跨平台统一表示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayMode {
    pub logical_width: u32,
    pub logical_height: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// 刷新率 × 100（例如 6000 = 60.00 Hz，0 表示未知/默认）。
    pub refresh_hz_x100: u32,
    /// 色深（Windows 通常 32；macOS 可为 32 或 0）。
    pub bits_per_pixel: u32,
    /// 是否为 HiDPI / Retina 逻辑缩放模式（`pixel_width > logical_width`）。
    pub is_hidpi: bool,
    /// OS 标记是否适合桌面 GUI 使用。
    pub is_usable_for_desktop: bool,
}

impl DisplayMode {
    pub fn aspect_ratio(&self) -> f64 {
        if self.logical_height == 0 {
            0.0
        } else {
            self.logical_width as f64 / self.logical_height as f64
        }
    }
}

/// 跨平台显示器目标标识（持久化到快照用于崩溃后精准定位原屏幕）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayTargetKey {
    pub platform: String,
    pub monitor_name: String,
    pub macos_display_id: Option<u32>,
}

/// 持久化到 `display_restore.json` 的原始模式快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayRestoreSnapshot {
    pub version: u8,
    pub pid: u32,
    pub created_unix_secs: u64,
    pub target: DisplayTargetKey,
    pub original_mode: DisplayMode,
}

/// 从主控端视口尺寸反推被控端目标物理模式的决策结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeMatchResult {
    /// 已在目标尺寸与比例容差内，无需切换。
    AlreadyMatched,
    /// 找到精确匹配模式。
    Exact(DisplayMode),
    /// 未找到精确匹配，但找到同宽高比（≤3%）且面积最接近的桌面可用模式。
    SameAspectNearest(DisplayMode),
    /// 无合适原生模式（或平台不支持），回退为仅动态调整编码分辨率。
    NoMatchFallbackEncodeOnly,
}

/// 切换尝试的返回状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeSwitchOutcome {
    /// 已成功切换至目标原生模式。
    Switched(DisplayMode),
    /// 当前已是最佳匹配，无需变更。
    Unchanged,
    /// 无匹配原生模式或平台不支持，回退动态编码分辨率。
    FallbackEncodeOnly,
}

fn is_candidate_desktop_usable(m: &DisplayMode) -> bool {
    m.is_usable_for_desktop
        && m.logical_width >= 800
        && m.logical_height >= 600
        && (m.bits_per_pixel == 0 || m.bits_per_pixel >= 24)
}

fn refresh_penalty(candidate_hz_x100: u32, current_hz_x100: u32) -> u32 {
    if candidate_hz_x100 == 0 || current_hz_x100 == 0 {
        return 0;
    }
    let diff = candidate_hz_x100.abs_diff(current_hz_x100);
    // 尽量避免从高刷退化到 30Hz 等极低刷新率
    let low_hz_penalty = if candidate_hz_x100 < 5000 && current_hz_x100 >= 5500 {
        50_000
    } else {
        0
    };
    diff + low_hz_penalty
}

/// 纯函数模式匹配算法：给定被控端支持的模式列表、当前模式及主控视口逻辑尺寸/缩放比，
/// 依次尝试「已匹配免切换 → 精确匹配 → 同比例最接近 → 无匹配回退仅改编码分辨率」。
pub fn select_best_display_mode(
    modes: &[DisplayMode],
    current: &DisplayMode,
    req_logical_w: u32,
    req_logical_h: u32,
    req_scale_x100: u16,
) -> ModeMatchResult {
    if req_logical_w < 640 || req_logical_h < 360 || modes.is_empty() {
        return ModeMatchResult::NoMatchFallbackEncodeOnly;
    }

    let req_ratio = req_logical_w as f64 / req_logical_h as f64;
    let cur_ratio = current.aspect_ratio();
    let want_hidpi = req_scale_x100 >= 150 && modes.iter().any(|m| m.is_hidpi);
    let scale = (req_scale_x100.max(50) as f64) / 100.0;
    let req_phys_w = (req_logical_w as f64 * scale).round() as u32;
    let req_phys_h = (req_logical_h as f64 * scale).round() as u32;

    // 若当前模式已经与目标逻辑尺寸或物理尺寸非常接近，则避免不必要的黑屏闪烁
    if cur_ratio > 0.0 && ((cur_ratio - req_ratio).abs() / req_ratio) <= 0.015 {
        let logical_close = current.logical_width.abs_diff(req_logical_w) <= 32
            && current.logical_height.abs_diff(req_logical_h) <= 32;
        let phys_close = current.pixel_width.abs_diff(req_phys_w) <= 64
            && current.pixel_height.abs_diff(req_phys_h) <= 64;
        if logical_close || phys_close {
            return ModeMatchResult::AlreadyMatched;
        }
    }

    let usable: Vec<&DisplayMode> = modes
        .iter()
        .filter(|m| is_candidate_desktop_usable(m))
        .collect();
    if usable.is_empty() {
        return ModeMatchResult::NoMatchFallbackEncodeOnly;
    }

    // 1) 精确匹配：逻辑分辨率精确一致，或（非 HiDPI 下）物理像素精确一致
    let exact = usable
        .iter()
        .copied()
        .filter(|m| {
            (m.logical_width == req_logical_w && m.logical_height == req_logical_h)
                || (!m.is_hidpi && m.pixel_width == req_phys_w && m.pixel_height == req_phys_h)
        })
        .min_by_key(|m| {
            let hidpi_miss = u32::from(m.is_hidpi != want_hidpi);
            let hz_pen = refresh_penalty(m.refresh_hz_x100, current.refresh_hz_x100);
            (hidpi_miss, hz_pen, std::cmp::Reverse(m.pixel_width))
        });

    if let Some(best) = exact {
        if best.logical_width == current.logical_width
            && best.logical_height == current.logical_height
            && best.pixel_width == current.pixel_width
            && best.pixel_height == current.pixel_height
            && best.is_hidpi == current.is_hidpi
        {
            return ModeMatchResult::AlreadyMatched;
        }
        return ModeMatchResult::Exact(best.clone());
    }

    // 2) 同宽高比（误差 ≤ 3%）最接近模式：优先保证不低于目标宽度的 75%，再按面积接近度与刷新率排序
    let target_area = (req_logical_w as i64) * (req_logical_h as i64);
    let same_aspect = usable
        .iter()
        .copied()
        .filter(|m| {
            let r = m.aspect_ratio();
            r > 0.0 && ((r - req_ratio).abs() / req_ratio) <= 0.03
        })
        .min_by_key(|m| {
            let too_small = u32::from(m.logical_width * 4 < req_logical_w * 3);
            let hidpi_miss = u32::from(m.is_hidpi != want_hidpi);
            let area = (m.logical_width as i64) * (m.logical_height as i64);
            let area_diff = (area - target_area).unsigned_abs();
            let hz_pen = refresh_penalty(m.refresh_hz_x100, current.refresh_hz_x100) as u64;
            (too_small, hidpi_miss, area_diff, hz_pen)
        });

    if let Some(best) = same_aspect {
        if best.logical_width == current.logical_width
            && best.logical_height == current.logical_height
            && best.pixel_width == current.pixel_width
            && best.pixel_height == current.pixel_height
            && best.is_hidpi == current.is_hidpi
        {
            return ModeMatchResult::AlreadyMatched;
        }
        return ModeMatchResult::SameAspectNearest(best.clone());
    }

    ModeMatchResult::NoMatchFallbackEncodeOnly
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn write_snapshot_atomic(path: &Path, snapshot: &DisplayRestoreSnapshot) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create dir for {}", path.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_vec_pretty(snapshot).context("serialize display restore snapshot")?;
    std::fs::write(&tmp, &json)
        .with_context(|| format!("failed to write temp snapshot {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("failed to commit snapshot {}", path.display()))?;
    Ok(())
}

/// 启动期崩溃自愈：若上次进程异常退出残留了 `display_restore.json`，立即恢复原始系统分辨率并清理文件。
pub fn recover_stale_display_mode(data_dir: &Path) {
    let path = data_dir.join(RESTORE_FILENAME);
    if !path.exists() {
        return;
    }
    let raw = match std::fs::read(&path) {
        Ok(b) => b,
        Err(err) => {
            warn!(%err, path = %path.display(), "failed to read stale display_restore.json");
            return;
        }
    };
    let snapshot: DisplayRestoreSnapshot = match serde_json::from_slice(&raw) {
        Ok(s) => s,
        Err(err) => {
            warn!(%err, path = %path.display(), "corrupted display_restore.json; removing");
            let _ = std::fs::remove_file(&path);
            return;
        }
    };
    info!(
        pid = snapshot.pid,
        target = %snapshot.target.monitor_name,
        orig_w = snapshot.original_mode.logical_width,
        orig_h = snapshot.original_mode.logical_height,
        "recovering stale host display mode from previous unclean exit"
    );
    if let Err(err) = platform_apply_mode(&snapshot.target, &snapshot.original_mode) {
        warn!(%err, "failed to restore stale display mode during startup recovery");
    } else {
        info!("stale host display mode restored successfully");
    }
    let _ = std::fs::remove_file(&path);
}

/// 活跃远控会话内的被控端物理分辨率守卫：
/// - 首次切换前记录最原始模式并原子落盘 `display_restore.json`；
/// - 后续多次缩放不会覆盖最原始快照；
/// - `restore_now()` 或 `Drop` 时自动还原原始分辨率并删除快照。
pub struct DisplayModeGuard {
    restore_path: PathBuf,
    original: Option<DisplayRestoreSnapshot>,
}

impl DisplayModeGuard {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            restore_path: data_dir.join(RESTORE_FILENAME),
            original: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.original.is_some()
    }

    /// 尝试将指定显示器热切换为最匹配主控视口的原生模式。
    pub fn match_to_viewport(
        &mut self,
        bounds: MonitorBounds,
        req_logical_w: u32,
        req_logical_h: u32,
        req_scale_x100: u16,
    ) -> Result<ModeSwitchOutcome> {
        let Some((target, current, modes)) = platform_query_display(bounds)? else {
            return Ok(ModeSwitchOutcome::FallbackEncodeOnly);
        };

        let matched = match select_best_display_mode(
            &modes,
            &current,
            req_logical_w,
            req_logical_h,
            req_scale_x100,
        ) {
            ModeMatchResult::AlreadyMatched => return Ok(ModeSwitchOutcome::Unchanged),
            ModeMatchResult::NoMatchFallbackEncodeOnly => {
                return Ok(ModeSwitchOutcome::FallbackEncodeOnly);
            }
            ModeMatchResult::Exact(m) | ModeMatchResult::SameAspectNearest(m) => m,
        };

        // 仅在首次切换（或切换到不同显示器）时记录最原始快照，避免二次缩放覆盖真实原始模式
        let need_snapshot = match &self.original {
            Some(snap) => snap.target != target,
            None => true,
        };
        if need_snapshot {
            if self.original.is_some() {
                self.restore_now();
            }
            let snap = DisplayRestoreSnapshot {
                version: SNAPSHOT_VERSION,
                pid: std::process::id(),
                created_unix_secs: now_unix_secs(),
                target: target.clone(),
                original_mode: current,
            };
            if let Err(err) = write_snapshot_atomic(&self.restore_path, &snap) {
                warn!(%err, "failed to persist display_restore.json; aborting OS mode switch for safety");
                return Ok(ModeSwitchOutcome::FallbackEncodeOnly);
            }
            self.original = Some(snap);
        }

        if let Err(err) = platform_apply_mode(&target, &matched) {
            warn!(%err, "failed to apply matched host display mode; keeping fallback");
            if need_snapshot {
                self.original = None;
                let _ = std::fs::remove_file(&self.restore_path);
            }
            return Ok(ModeSwitchOutcome::FallbackEncodeOnly);
        }

        info!(
            target = %target.monitor_name,
            w = matched.logical_width,
            h = matched.logical_height,
            px_w = matched.pixel_width,
            px_h = matched.pixel_height,
            hz = matched.refresh_hz_x100,
            hidpi = matched.is_hidpi,
            "switched host physical display mode"
        );
        Ok(ModeSwitchOutcome::Switched(matched))
    }

    /// 立即恢复被控端原始分辨率并清理快照（幂等）。返回 `true` 表示确实执行了还原。
    pub fn restore_now(&mut self) -> bool {
        let Some(snap) = self.original.take() else {
            return false;
        };
        info!(
            target = %snap.target.monitor_name,
            orig_w = snap.original_mode.logical_width,
            orig_h = snap.original_mode.logical_height,
            "restoring host original display mode"
        );
        if let Err(err) = platform_apply_mode(&snap.target, &snap.original_mode) {
            warn!(%err, "failed to restore host original display mode");
        }
        let _ = std::fs::remove_file(&self.restore_path);
        true
    }
}

impl Drop for DisplayModeGuard {
    fn drop(&mut self) {
        let _ = self.restore_now();
    }
}

/// 枚举指定显示器所有桌面可用模式，按 `(logical_width, logical_height, is_hidpi)` 去重并按面积降序返回（上限 24 项）。
pub fn list_usable_display_modes(bounds: MonitorBounds) -> Vec<DisplayMode> {
    let Ok(Some((_, _, raw_modes))) = platform_query_display(bounds) else {
        return Vec::new();
    };
    let mut dedup: Vec<DisplayMode> = Vec::new();
    for m in raw_modes.into_iter().filter(is_candidate_desktop_usable) {
        if let Some(existing) = dedup.iter_mut().find(|e| {
            e.logical_width == m.logical_width
                && e.logical_height == m.logical_height
                && e.is_hidpi == m.is_hidpi
        }) {
            if m.refresh_hz_x100 > existing.refresh_hz_x100 {
                *existing = m;
            }
        } else {
            dedup.push(m);
        }
    }
    dedup.sort_by(|a, b| {
        let area_a = (a.logical_width as u64) * (a.logical_height as u64);
        let area_b = (b.logical_width as u64) * (b.logical_height as u64);
        area_b
            .cmp(&area_a)
            .then_with(|| b.is_hidpi.cmp(&a.is_hidpi))
            .then_with(|| b.refresh_hz_x100.cmp(&a.refresh_hz_x100))
    });
    dedup.truncate(24);
    dedup
}

fn platform_query_display(
    bounds: MonitorBounds,
) -> Result<Option<(DisplayTargetKey, DisplayMode, Vec<DisplayMode>)>> {
    #[cfg(target_os = "windows")]
    {
        win_impl::query_display(bounds)
    }
    #[cfg(target_os = "macos")]
    {
        macos_impl::query_display(bounds)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = bounds;
        Ok(None)
    }
}

fn platform_apply_mode(target: &DisplayTargetKey, mode: &DisplayMode) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        win_impl::apply_mode(target, mode)
    }
    #[cfg(target_os = "macos")]
    {
        macos_impl::apply_mode(target, mode)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (target, mode);
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod win_impl {
    use std::ffi::c_void;

    use anyhow::{Result, bail};

    use super::{DisplayMode, DisplayTargetKey};
    use crate::input::MonitorBounds;

    const ENUM_CURRENT_SETTINGS: u32 = u32::MAX;
    const DISPLAY_DEVICE_ACTIVE: u32 = 0x0000_0001;
    const DISPLAY_DEVICE_PRIMARY_DEVICE: u32 = 0x0000_0004;
    const CDS_TEST: u32 = 0x0000_0002;
    const CDS_FULLSCREEN: u32 = 0x0000_0004;
    const DISP_CHANGE_SUCCESSFUL: i32 = 0;

    const DM_BITSPERPEL: u32 = 0x0004_0000;
    const DM_PELSWIDTH: u32 = 0x0008_0000;
    const DM_PELSHEIGHT: u32 = 0x0010_0000;
    const DM_DISPLAYFREQUENCY: u32 = 0x0040_0000;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PointL {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DevModeW {
        dm_device_name: [u16; 32],
        dm_spec_version: u16,
        dm_driver_version: u16,
        dm_size: u16,
        dm_driver_extra: u16,
        dm_fields: u32,
        dm_position: PointL,
        dm_display_orientation: u32,
        dm_display_fixed_output: u32,
        dm_color: i16,
        dm_duplex: i16,
        dm_y_resolution: i16,
        dm_tt_option: i16,
        dm_collate: i16,
        dm_form_name: [u16; 32],
        dm_log_pixels: u16,
        dm_bits_per_pel: u32,
        dm_pels_width: u32,
        dm_pels_height: u32,
        dm_display_flags: u32,
        dm_display_frequency: u32,
        dm_icm_method: u32,
        dm_icm_intent: u32,
        dm_media_type: u32,
        dm_dither_type: u32,
        dm_reserved1: u32,
        dm_reserved2: u32,
        dm_panning_width: u32,
        dm_panning_height: u32,
    }

    impl DevModeW {
        fn zeroed() -> Self {
            // SAFETY: 纯 POD C 结构体，全零初始化后再填入 dm_size。
            let mut dm: Self = unsafe { std::mem::zeroed() };
            dm.dm_size = std::mem::size_of::<Self>() as u16;
            dm
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DisplayDeviceW {
        cb: u32,
        device_name: [u16; 32],
        device_string: [u16; 128],
        state_flags: u32,
        device_id: [u16; 128],
        device_key: [u16; 128],
    }

    impl DisplayDeviceW {
        fn zeroed() -> Self {
            // SAFETY: 纯 POD C 结构体，全零初始化后再填入 cb。
            let mut dd: Self = unsafe { std::mem::zeroed() };
            dd.cb = std::mem::size_of::<Self>() as u32;
            dd
        }
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumDisplayDevicesW(
            lp_device: *const u16,
            i_dev_num: u32,
            lp_display_device: *mut DisplayDeviceW,
            dw_flags: u32,
        ) -> i32;
        fn EnumDisplaySettingsExW(
            lpsz_device_name: *const u16,
            i_mode_num: u32,
            lp_dev_mode: *mut DevModeW,
            dw_flags: u32,
        ) -> i32;
        fn ChangeDisplaySettingsExW(
            lpsz_device_name: *const u16,
            lp_dev_mode: *mut DevModeW,
            hwnd: *mut c_void,
            dw_flags: u32,
            lparam: *mut c_void,
        ) -> i32;
    }

    fn utf16_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn string_to_utf16_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn devmode_to_display_mode(dm: &DevModeW) -> DisplayMode {
        DisplayMode {
            logical_width: dm.dm_pels_width,
            logical_height: dm.dm_pels_height,
            pixel_width: dm.dm_pels_width,
            pixel_height: dm.dm_pels_height,
            refresh_hz_x100: dm.dm_display_frequency.saturating_mul(100),
            bits_per_pixel: dm.dm_bits_per_pel,
            is_hidpi: false,
            is_usable_for_desktop: dm.dm_pels_width >= 800
                && dm.dm_pels_height >= 600
                && dm.dm_bits_per_pel >= 24,
        }
    }

    fn find_device_for_bounds(bounds: MonitorBounds) -> Option<(String, DevModeW)> {
        let mut fallback: Option<(String, DevModeW)> = None;
        for idx in 0..32u32 {
            let mut dd = DisplayDeviceW::zeroed();
            // SAFETY: Win32 枚举活跃显示设备。
            let ok = unsafe { EnumDisplayDevicesW(std::ptr::null(), idx, &raw mut dd, 0) };
            if ok == 0 {
                break;
            }
            if (dd.state_flags & DISPLAY_DEVICE_ACTIVE) == 0 {
                continue;
            }
            let mut cur_dm = DevModeW::zeroed();
            // SAFETY: 读取该设备的当前显示模式。
            let has_mode = unsafe {
                EnumDisplaySettingsExW(
                    dd.device_name.as_ptr(),
                    ENUM_CURRENT_SETTINGS,
                    &raw mut cur_dm,
                    0,
                )
            };
            if has_mode == 0 {
                continue;
            }
            let name = utf16_to_string(&dd.device_name);
            if cur_dm.dm_position.x == bounds.origin_x && cur_dm.dm_position.y == bounds.origin_y {
                return Some((name, cur_dm));
            }
            if (dd.state_flags & DISPLAY_DEVICE_PRIMARY_DEVICE) != 0 || fallback.is_none() {
                fallback = Some((name, cur_dm));
            }
        }
        fallback
    }

    pub fn query_display(
        bounds: MonitorBounds,
    ) -> Result<Option<(DisplayTargetKey, DisplayMode, Vec<DisplayMode>)>> {
        let Some((device_name, cur_dm)) = find_device_for_bounds(bounds) else {
            return Ok(None);
        };
        let dev_w = string_to_utf16_nul(&device_name);
        let mut modes = Vec::new();
        for mode_idx in 0..4096u32 {
            let mut dm = DevModeW::zeroed();
            // SAFETY: 枚举该设备支持的全部桌面模式。
            let ok = unsafe { EnumDisplaySettingsExW(dev_w.as_ptr(), mode_idx, &raw mut dm, 0) };
            if ok == 0 {
                break;
            }
            modes.push(devmode_to_display_mode(&dm));
        }
        let target = DisplayTargetKey {
            platform: "windows".to_string(),
            monitor_name: device_name,
            macos_display_id: None,
        };
        Ok(Some((target, devmode_to_display_mode(&cur_dm), modes)))
    }

    pub fn apply_mode(target: &DisplayTargetKey, mode: &DisplayMode) -> Result<()> {
        let dev_w = string_to_utf16_nul(&target.monitor_name);
        let mut dm = DevModeW::zeroed();
        // SAFETY: 读取当前 DEVMODEW 作为基础模板，保留其他未修改字段。
        let ok = unsafe {
            EnumDisplaySettingsExW(dev_w.as_ptr(), ENUM_CURRENT_SETTINGS, &raw mut dm, 0)
        };
        if ok == 0 {
            bail!(
                "EnumDisplaySettingsExW failed for {}",
                target.monitor_name
            );
        }
        dm.dm_pels_width = mode.pixel_width;
        dm.dm_pels_height = mode.pixel_height;
        dm.dm_fields = DM_PELSWIDTH | DM_PELSHEIGHT;
        if mode.bits_per_pixel >= 24 {
            dm.dm_bits_per_pel = mode.bits_per_pixel;
            dm.dm_fields |= DM_BITSPERPEL;
        }
        if mode.refresh_hz_x100 >= 100 {
            dm.dm_display_frequency = mode.refresh_hz_x100 / 100;
            dm.dm_fields |= DM_DISPLAYFREQUENCY;
        }

        // 先 CDS_TEST 预检，拒绝任何不被驱动接受的模式
        // SAFETY: 仅做合法性探测，不修改实际显示状态。
        let test_ret = unsafe {
            ChangeDisplaySettingsExW(
                dev_w.as_ptr(),
                &raw mut dm,
                std::ptr::null_mut(),
                CDS_TEST,
                std::ptr::null_mut(),
            )
        };
        if test_ret != DISP_CHANGE_SUCCESSFUL {
            bail!(
                "CDS_TEST rejected mode {}x{}@{}Hz (code={test_ret})",
                mode.pixel_width,
                mode.pixel_height,
                mode.refresh_hz_x100 / 100
            );
        }

        // 使用 CDS_FULLSCREEN 临时生效，不写入注册表
        // SAFETY: 经 CDS_TEST 验证通过的合法模式切换。
        let apply_ret = unsafe {
            ChangeDisplaySettingsExW(
                dev_w.as_ptr(),
                &raw mut dm,
                std::ptr::null_mut(),
                CDS_FULLSCREEN,
                std::ptr::null_mut(),
            )
        };
        if apply_ret != DISP_CHANGE_SUCCESSFUL {
            bail!(
                "ChangeDisplaySettingsExW failed for {}x{} (code={apply_ret})",
                mode.pixel_width,
                mode.pixel_height
            );
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::ffi::c_void;

    use anyhow::{Result, bail};

    use super::{DisplayMode, DisplayTargetKey};
    use crate::input::MonitorBounds;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CG_CONFIGURE_FOR_SESSION: u32 = 1;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        #[link_name = "kCFBooleanTrue"]
        static K_CF_BOOLEAN_TRUE: *const c_void;
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> *const c_void;
        fn CFDictionaryCreate(
            allocator: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        fn CFArrayGetCount(the_array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGGetActiveDisplayList(
            max_displays: u32,
            active_displays: *mut u32,
            display_count: *mut u32,
        ) -> i32;
        fn CGDisplayBounds(display: u32) -> CGRect;
        fn CGDisplayCopyDisplayMode(display: u32) -> *const c_void;
        fn CGDisplayCopyAllDisplayModes(display: u32, options: *const c_void) -> *const c_void;
        fn CGDisplayModeGetWidth(mode: *const c_void) -> usize;
        fn CGDisplayModeGetHeight(mode: *const c_void) -> usize;
        fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
        fn CGDisplayModeGetPixelHeight(mode: *const c_void) -> usize;
        fn CGDisplayModeGetRefreshRate(mode: *const c_void) -> f64;
        fn CGDisplayModeIsUsableForDesktopGUI(mode: *const c_void) -> bool;
        fn CGDisplayModeRelease(mode: *const c_void);
        fn CGBeginDisplayConfiguration(config: *mut *mut c_void) -> i32;
        fn CGConfigureDisplayWithDisplayMode(
            config: *mut c_void,
            display: u32,
            mode: *const c_void,
            options: *const c_void,
        ) -> i32;
        fn CGCompleteDisplayConfiguration(config: *mut c_void, option: u32) -> i32;
        fn CGCancelDisplayConfiguration(config: *mut c_void) -> i32;
    }

    struct CfOwned(*const c_void);
    impl Drop for CfOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: 释放由 Create/Copy 返回的 CF 对象。
                unsafe { CFRelease(self.0) };
            }
        }
    }

    struct CgModeOwned(*const c_void);
    impl Drop for CgModeOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: 释放由 CGDisplayCopyDisplayMode 返回的模式句柄。
                unsafe { CGDisplayModeRelease(self.0) };
            }
        }
    }

    fn build_duplicate_modes_options() -> Option<(CfOwned, CfOwned)> {
        let key_bytes = b"kCGDisplayShowDuplicateLowResolutionModes";
        // SAFETY: 创建临时 CFString 与单键 CFDictionary。
        let key = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                key_bytes.as_ptr(),
                key_bytes.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        if key.is_null() {
            return None;
        }
        let key_guard = CfOwned(key);
        let keys = [key_guard.0];
        let vals = [unsafe { K_CF_BOOLEAN_TRUE }];
        let dict = unsafe {
            CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                vals.as_ptr(),
                1,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if dict.is_null() {
            return None;
        }
        Some((key_guard, CfOwned(dict)))
    }

    fn cg_mode_to_display_mode(mode_ref: *const c_void) -> DisplayMode {
        // SAFETY: mode_ref 为有效 CGDisplayModeRef。
        let (lw, lh, pw, ph, hz, usable) = unsafe {
            (
                CGDisplayModeGetWidth(mode_ref) as u32,
                CGDisplayModeGetHeight(mode_ref) as u32,
                CGDisplayModeGetPixelWidth(mode_ref) as u32,
                CGDisplayModeGetPixelHeight(mode_ref) as u32,
                CGDisplayModeGetRefreshRate(mode_ref),
                CGDisplayModeIsUsableForDesktopGUI(mode_ref),
            )
        };
        DisplayMode {
            logical_width: lw,
            logical_height: lh,
            pixel_width: pw,
            pixel_height: ph,
            refresh_hz_x100: if hz.is_finite() && hz > 0.0 {
                (hz * 100.0).round() as u32
            } else {
                0
            },
            bits_per_pixel: 32,
            is_hidpi: pw > lw && ph > lh,
            is_usable_for_desktop: usable,
        }
    }

    fn find_display_id(bounds: MonitorBounds) -> u32 {
        let mut ids = [0u32; 16];
        let mut count = 0u32;
        // SAFETY: 查询活跃显示器列表。
        let ret = unsafe { CGGetActiveDisplayList(16, ids.as_mut_ptr(), &raw mut count) };
        if ret == 0 {
            for &id in &ids[..(count as usize).min(ids.len())] {
                // SAFETY: 读取该显示器逻辑边界。
                let r = unsafe { CGDisplayBounds(id) };
                if (r.origin.x.round() as i32 - bounds.origin_x).abs() <= 2
                    && (r.origin.y.round() as i32 - bounds.origin_y).abs() <= 2
                {
                    return id;
                }
            }
        }
        // SAFETY: 回退至主显示器。
        unsafe { CGMainDisplayID() }
    }

    pub fn query_display(
        bounds: MonitorBounds,
    ) -> Result<Option<(DisplayTargetKey, DisplayMode, Vec<DisplayMode>)>> {
        let display_id = find_display_id(bounds);
        // SAFETY: 复制当前模式句柄。
        let cur_ptr = unsafe { CGDisplayCopyDisplayMode(display_id) };
        if cur_ptr.is_null() {
            return Ok(None);
        }
        let cur_guard = CgModeOwned(cur_ptr);
        let current = cg_mode_to_display_mode(cur_guard.0);

        let _opts = build_duplicate_modes_options();
        let opts_ptr = _opts.as_ref().map_or(std::ptr::null(), |(_, d)| d.0);
        // SAFETY: 枚举该显示器支持的全部模式（含 HiDPI 逻辑缩放模式）。
        let arr_ptr = unsafe { CGDisplayCopyAllDisplayModes(display_id, opts_ptr) };
        if arr_ptr.is_null() {
            return Ok(None);
        }
        let arr_guard = CfOwned(arr_ptr);
        let count = unsafe { CFArrayGetCount(arr_guard.0) };
        let mut modes = Vec::with_capacity(count.max(0) as usize);
        for i in 0..count {
            let m_ptr = unsafe { CFArrayGetValueAtIndex(arr_guard.0, i) };
            if !m_ptr.is_null() {
                modes.push(cg_mode_to_display_mode(m_ptr));
            }
        }

        let target = DisplayTargetKey {
            platform: "macos".to_string(),
            monitor_name: format!("CGDisplay-{display_id}"),
            macos_display_id: Some(display_id),
        };
        Ok(Some((target, current, modes)))
    }

    pub fn apply_mode(target: &DisplayTargetKey, mode: &DisplayMode) -> Result<()> {
        let display_id = target
            .macos_display_id
            .unwrap_or_else(|| unsafe { CGMainDisplayID() });
        let _opts = build_duplicate_modes_options();
        let opts_ptr = _opts.as_ref().map_or(std::ptr::null(), |(_, d)| d.0);
        // SAFETY: 重新枚举查找与目标完全一致的 CGDisplayModeRef。
        let arr_ptr = unsafe { CGDisplayCopyAllDisplayModes(display_id, opts_ptr) };
        if arr_ptr.is_null() {
            bail!("CGDisplayCopyAllDisplayModes returned null for display {display_id}");
        }
        let arr_guard = CfOwned(arr_ptr);
        let count = unsafe { CFArrayGetCount(arr_guard.0) };
        let mut found_ptr: *const c_void = std::ptr::null();
        for i in 0..count {
            let m_ptr = unsafe { CFArrayGetValueAtIndex(arr_guard.0, i) };
            if m_ptr.is_null() {
                continue;
            }
            let cand = cg_mode_to_display_mode(m_ptr);
            if cand.logical_width == mode.logical_width
                && cand.logical_height == mode.logical_height
                && cand.pixel_width == mode.pixel_width
                && cand.pixel_height == mode.pixel_height
                && cand.refresh_hz_x100 == mode.refresh_hz_x100
            {
                found_ptr = m_ptr;
                break;
            }
        }
        if found_ptr.is_null() {
            bail!(
                "requested CGDisplayMode {}x{} (px {}x{}) not found",
                mode.logical_width,
                mode.logical_height,
                mode.pixel_width,
                mode.pixel_height
            );
        }

        let mut config: *mut c_void = std::ptr::null_mut();
        // SAFETY: 事务性配置该显示器为会话级模式（kCGConfigureForSession）。
        let begin_ret = unsafe { CGBeginDisplayConfiguration(&raw mut config) };
        if begin_ret != 0 || config.is_null() {
            bail!("CGBeginDisplayConfiguration failed (code={begin_ret})");
        }
        let cfg_ret = unsafe {
            CGConfigureDisplayWithDisplayMode(config, display_id, found_ptr, std::ptr::null())
        };
        if cfg_ret != 0 {
            unsafe {
                let _ = CGCancelDisplayConfiguration(config);
            }
            bail!("CGConfigureDisplayWithDisplayMode failed (code={cfg_ret})");
        }
        let done_ret = unsafe { CGCompleteDisplayConfiguration(config, K_CG_CONFIGURE_FOR_SESSION) };
        if done_ret != 0 {
            bail!("CGCompleteDisplayConfiguration failed (code={done_ret})");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_mode(lw: u32, lh: u32, pw: u32, ph: u32, hz: u32) -> DisplayMode {
        DisplayMode {
            logical_width: lw,
            logical_height: lh,
            pixel_width: pw,
            pixel_height: ph,
            refresh_hz_x100: hz,
            bits_per_pixel: 32,
            is_hidpi: pw > lw && ph > lh,
            is_usable_for_desktop: true,
        }
    }

    #[test]
    fn select_best_display_mode_prefers_exact_hidpi_and_current_refresh() {
        let cur = mk_mode(1920, 1080, 3840, 2160, 6000);
        let modes = vec![
            mk_mode(1440, 900, 1440, 900, 6000),
            mk_mode(1440, 900, 2880, 1800, 3000),
            mk_mode(1440, 900, 2880, 1800, 6000),
            cur.clone(),
        ];
        // Retina 2.0x 客户端请求 1440x900：应选中 HiDPI 2880x1800 @ 60Hz
        let res = select_best_display_mode(&modes, &cur, 1440, 900, 200);
        assert_eq!(res, ModeMatchResult::Exact(mk_mode(1440, 900, 2880, 1800, 6000)));
    }

    #[test]
    fn select_best_display_mode_falls_back_to_same_aspect_or_encode_only() {
        let cur = mk_mode(2560, 1440, 2560, 1440, 6000);
        let modes = vec![
            mk_mode(1920, 1080, 1920, 1080, 6000),
            mk_mode(1600, 900, 1600, 900, 6000),
            cur.clone(),
        ];
        // 请求 16:9 的 1500x844 -> 无精确匹配，命中同比例最接近的 1600x900
        assert_eq!(
            select_best_display_mode(&modes, &cur, 1500, 844, 100),
            ModeMatchResult::SameAspectNearest(mk_mode(1600, 900, 1600, 900, 6000))
        );
        // 请求 21:9 超宽比例 -> 无同比例模式，拒绝拉伸并回退仅改编码分辨率
        assert_eq!(
            select_best_display_mode(&modes, &cur, 2560, 1080, 100),
            ModeMatchResult::NoMatchFallbackEncodeOnly
        );
    }

    #[test]
    fn select_best_display_mode_returns_already_matched_within_tolerance() {
        let cur = mk_mode(1920, 1080, 1920, 1080, 6000);
        let modes = vec![cur.clone(), mk_mode(1280, 720, 1280, 720, 6000)];
        assert_eq!(
            select_best_display_mode(&modes, &cur, 1910, 1074, 100),
            ModeMatchResult::AlreadyMatched
        );
    }

    #[test]
    fn snapshot_atomic_write_and_corrupted_recovery_cleanup() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "meshdesk-display-mode-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let path = tmp_dir.join(RESTORE_FILENAME);

        let snap = DisplayRestoreSnapshot {
            version: SNAPSHOT_VERSION,
            pid: 12345,
            created_unix_secs: 1_700_000_000,
            target: DisplayTargetKey {
                platform: "linux".to_string(),
                monitor_name: "DP-1".to_string(),
                macos_display_id: None,
            },
            original_mode: mk_mode(1920, 1080, 1920, 1080, 6000),
        };
        write_snapshot_atomic(&path, &snap).expect("atomic write");
        assert!(path.exists());
        let parsed: DisplayRestoreSnapshot =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("parse");
        assert_eq!(parsed, snap);

        // 写入损坏文件并验证启动自愈安全清理不 panic
        std::fs::write(&path, b"{corrupted").expect("write corrupted");
        recover_stale_display_mode(&tmp_dir);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
