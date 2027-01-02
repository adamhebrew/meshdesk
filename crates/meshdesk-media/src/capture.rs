use anyhow::{Context, Result, anyhow};
use xcap::Monitor;

use crate::input::MonitorBounds;

/// 采集到的原始 RGBA 桌面帧。
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// 单次采图结果：区分有新像素帧与硬件通知桌面静止无变化（零拷贝跳过）。
#[derive(Debug, Clone)]
pub enum CaptureOutcome {
    Frame(CapturedFrame),
    Unchanged,
}

enum NativeBackend {
    #[cfg(target_os = "windows")]
    Dxgi(crate::capture_dxgi::DxgiDuplicator),
    #[cfg(target_os = "macos")]
    MacOsCg(crate::capture_macos::MacOsDisplayCapturer),
    Xcap,
}

/// 显示器摘要信息（用于 `--list-monitors`、多屏切换与高 DPI 坐标映射）。
#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u16,
    pub height: u16,
    pub scale_factor: f32,
    pub is_primary: bool,
}

/// 将显示器逻辑边界换算为预期的物理采图像素尺寸。
/// macOS 上 `xcap::Monitor::width()/height()` 返回逻辑点，而 `capture_image()` 返回物理像素；
/// Windows / Linux 上 `Monitor::width()/height()` 已直接对应物理像素。
pub fn physical_dimensions_for_bounds(bounds: MonitorBounds) -> (u16, u16) {
    #[cfg(target_os = "macos")]
    {
        let scale = if bounds.scale_factor.is_finite() && bounds.scale_factor > 0.0 {
            bounds.scale_factor.clamp(1.0, 4.0)
        } else {
            1.0
        };
        let pw = ((bounds.width as f32) * scale)
            .round()
            .clamp(1.0, u16::MAX as f32) as u16;
        let ph = ((bounds.height as f32) * scale)
            .round()
            .clamp(1.0, u16::MAX as f32) as u16;
        (pw, ph)
    }
    #[cfg(not(target_os = "macos"))]
    {
        (bounds.width.max(1), bounds.height.max(1))
    }
}

impl MonitorInfo {
    pub fn bounds(&self) -> MonitorBounds {
        MonitorBounds {
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            width: self.width.max(1),
            height: self.height.max(1),
            scale_factor: if self.scale_factor.is_finite() && self.scale_factor > 0.0 {
                self.scale_factor
            } else {
                1.0
            },
        }
    }

    pub fn physical_dimensions(&self) -> (u16, u16) {
        physical_dimensions_for_bounds(self.bounds())
    }
}

/// 跨平台桌面采集器（Windows 原生 DXGI Desktop Duplication / macOS 原生 CoreGraphics，自动回退 `xcap`）。
pub struct ScreenCapturer {
    monitor: Monitor,
    backend: NativeBackend,
    monitor_index: usize,
    monitor_count: usize,
    bounds: MonitorBounds,
}

impl ScreenCapturer {
    /// 列出当前主机所有可用显示器。
    pub fn list_monitors() -> Result<Vec<MonitorInfo>> {
        let monitors = Monitor::all().context("failed to enumerate monitors")?;
        let mut list = Vec::with_capacity(monitors.len());
        for (index, m) in monitors.iter().enumerate() {
            list.push(MonitorInfo {
                index,
                name: m.name().unwrap_or_else(|_| format!("Monitor-{index}")),
                origin_x: m.x().unwrap_or(0),
                origin_y: m.y().unwrap_or(0),
                width: m.width().unwrap_or(1920) as u16,
                height: m.height().unwrap_or(1080) as u16,
                scale_factor: m.scale_factor().unwrap_or(1.0),
                is_primary: m.is_primary().unwrap_or(false),
            });
        }
        Ok(list)
    }

    /// 打开主显示器（若未标记主屏则回退至第一块显示器）。
    pub fn primary() -> Result<Self> {
        let monitors = Monitor::all().context("failed to enumerate monitors")?;
        if monitors.is_empty() {
            return Err(anyhow!("no monitors detected on host"));
        }
        let idx = monitors
            .iter()
            .position(|m| m.is_primary().unwrap_or(false))
            .unwrap_or(0);
        Self::from_monitors(&monitors, idx)
    }

    /// 按索引打开指定显示器（越界时自动取模回绕，便于热键循环切屏）。
    pub fn by_index(index: usize) -> Result<Self> {
        let monitors = Monitor::all().context("failed to enumerate monitors")?;
        if monitors.is_empty() {
            return Err(anyhow!("no monitors detected on host"));
        }
        let safe_idx = index % monitors.len();
        Self::from_monitors(&monitors, safe_idx)
    }

    /// 按预期边界优先匹配目标显示器（用于激活 4K 虚拟屏后确定性绑定采图目标），找不到时安全回退主屏。
    pub fn by_matching_bounds(target: MonitorBounds) -> Result<Self> {
        let monitors = Monitor::all().context("failed to enumerate monitors")?;
        if monitors.is_empty() {
            return Err(anyhow!("no monitors detected on host"));
        }
        let matched = monitors
            .iter()
            .position(|m| {
                m.x().unwrap_or(0) == target.origin_x
                    && m.y().unwrap_or(0) == target.origin_y
                    && (m.width().unwrap_or(0) as u16) == target.width
                    && (m.height().unwrap_or(0) as u16) == target.height
            })
            .or_else(|| {
                monitors.iter().position(|m| {
                    (m.width().unwrap_or(0) as u16) == target.width
                        && (m.height().unwrap_or(0) as u16) == target.height
                })
            })
            .or_else(|| monitors.iter().position(|m| m.is_primary().unwrap_or(false)))
            .unwrap_or(0);
        Self::from_monitors(&monitors, matched)
    }

    fn from_monitors(monitors: &[Monitor], idx: usize) -> Result<Self> {
        let monitor = monitors[idx].clone();
        let bounds = MonitorBounds {
            origin_x: monitor.x().unwrap_or(0),
            origin_y: monitor.y().unwrap_or(0),
            width: monitor.width().unwrap_or(1920).max(1) as u16,
            height: monitor.height().unwrap_or(1080).max(1) as u16,
            scale_factor: monitor.scale_factor().unwrap_or(1.0),
        };
        #[cfg(target_os = "windows")]
        let backend = match crate::capture_dxgi::DxgiDuplicator::for_bounds(bounds) {
            Ok(dup) => NativeBackend::Dxgi(dup),
            Err(err) => {
                tracing::warn!(%err, "DXGI desktop duplication unavailable; falling back to xcap");
                NativeBackend::Xcap
            }
        };
        #[cfg(target_os = "macos")]
        let backend = match crate::capture_macos::MacOsDisplayCapturer::for_bounds(bounds) {
            Ok(cg) => NativeBackend::MacOsCg(cg),
            Err(err) => {
                tracing::warn!(%err, "macOS CoreGraphics capturer unavailable; falling back to xcap");
                NativeBackend::Xcap
            }
        };
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let backend = NativeBackend::Xcap;

        Ok(Self {
            monitor,
            backend,
            monitor_index: idx,
            monitor_count: monitors.len(),
            bounds,
        })
    }

    pub fn backend_name(&self) -> &'static str {
        match &self.backend {
            #[cfg(target_os = "windows")]
            NativeBackend::Dxgi(_) => "windows-dxgi-duplication",
            #[cfg(target_os = "macos")]
            NativeBackend::MacOsCg(_) => "macos-coregraphics",
            NativeBackend::Xcap => "xcap",
        }
    }

    /// 后端是否已在 `capture_next(timeout_ms)` 内以事件驱动方式等待硬件合成器（如 DXGI）。
    pub fn is_event_driven_wait(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            matches!(self.backend, NativeBackend::Dxgi(_))
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    pub fn monitor_index(&self) -> usize {
        self.monitor_index
    }

    pub fn monitor_count(&self) -> usize {
        self.monitor_count
    }

    pub fn screen_dimensions(&self) -> (u16, u16) {
        (self.bounds.width, self.bounds.height)
    }

    /// 返回被控端实际物理采图像素尺寸（保留 `screen_dimensions` 供输入坐标映射）。
    pub fn physical_dimensions(&self) -> (u16, u16) {
        physical_dimensions_for_bounds(self.bounds)
    }

    pub fn monitor_bounds(&self) -> MonitorBounds {
        self.bounds
    }

    /// 采集下一帧；Windows DXGI 静止时可在 `timeout_ms` 超时后零拷贝返回 `CaptureOutcome::Unchanged`。
    pub fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome> {
        #[cfg(not(target_os = "windows"))]
        let _ = timeout_ms;

        match &mut self.backend {
            #[cfg(target_os = "windows")]
            NativeBackend::Dxgi(dup) => dup.capture_next(timeout_ms),
            #[cfg(target_os = "macos")]
            NativeBackend::MacOsCg(cg) => match cg.capture_frame() {
                Ok(out) => Ok(out),
                Err(err) => {
                    tracing::warn!(%err, "macOS CoreGraphics capture failed; switching to xcap fallback");
                    self.backend = NativeBackend::Xcap;
                    self.capture_xcap().map(CaptureOutcome::Frame)
                }
            },
            NativeBackend::Xcap => self.capture_xcap().map(CaptureOutcome::Frame),
        }
    }

    pub fn capture(&self) -> Result<CapturedFrame> {
        self.capture_xcap()
    }

    fn capture_xcap(&self) -> Result<CapturedFrame> {
        let img = self
            .monitor
            .capture_image()
            .context("failed to capture monitor frame")?;
        let width = img.width() as usize;
        let height = img.height() as usize;
        let rgba = img.into_raw();
        Ok(CapturedFrame {
            width,
            height,
            rgba,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_dimensions_respects_platform_hidpi_semantics() {
        let retina = MonitorBounds {
            origin_x: 0,
            origin_y: 0,
            width: 1512,
            height: 982,
            scale_factor: 2.0,
        };
        let (pw, ph) = physical_dimensions_for_bounds(retina);
        #[cfg(target_os = "macos")]
        assert_eq!((pw, ph), (3024, 1964));
        #[cfg(not(target_os = "macos"))]
        assert_eq!((pw, ph), (1512, 982));
    }

    #[test]
    fn capture_outcome_distinguishes_frame_and_unchanged() {
        let frame = CaptureOutcome::Frame(CapturedFrame {
            width: 2,
            height: 2,
            rgba: vec![255; 16],
        });
        assert!(matches!(frame, CaptureOutcome::Frame(ref f) if f.width == 2 && f.height == 2));
        assert!(matches!(CaptureOutcome::Unchanged, CaptureOutcome::Unchanged));
    }
}
