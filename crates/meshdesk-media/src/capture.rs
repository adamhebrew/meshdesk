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
}

/// 基于 `xcap` 的跨平台桌面采集器（Windows: DXGI / macOS: CoreGraphics/SCK）。
pub struct ScreenCapturer {
    monitor: Monitor,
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

    fn from_monitors(monitors: &[Monitor], idx: usize) -> Result<Self> {
        let monitor = monitors[idx].clone();
        let bounds = MonitorBounds {
            origin_x: monitor.x().unwrap_or(0),
            origin_y: monitor.y().unwrap_or(0),
            width: monitor.width().unwrap_or(1920).max(1) as u16,
            height: monitor.height().unwrap_or(1080).max(1) as u16,
            scale_factor: monitor.scale_factor().unwrap_or(1.0),
        };
        Ok(Self {
            monitor,
            monitor_index: idx,
            monitor_count: monitors.len(),
            bounds,
        })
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

    pub fn monitor_bounds(&self) -> MonitorBounds {
        self.bounds
    }

    pub fn capture(&self) -> Result<CapturedFrame> {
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
