use anyhow::{Context, Result, anyhow};
use xcap::Monitor;

/// 采集到的原始 RGBA 桌面帧。
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// 基于 `xcap` 的跨平台桌面采集器（Windows: DXGI / macOS: CoreGraphics/SCK）。
pub struct ScreenCapturer {
    monitor: Monitor,
    screen_width: u16,
    screen_height: u16,
}

impl ScreenCapturer {
    /// 打开主显示器（若未标记主屏则回退至第一块显示器）。
    pub fn primary() -> Result<Self> {
        let monitors = Monitor::all().context("failed to enumerate monitors")?;
        if monitors.is_empty() {
            return Err(anyhow!("no monitors detected on host"));
        }

        let monitor = monitors
            .iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .cloned()
            .unwrap_or_else(|| monitors[0].clone());

        let screen_width = monitor.width().unwrap_or(1920) as u16;
        let screen_height = monitor.height().unwrap_or(1080) as u16;

        Ok(Self {
            monitor,
            screen_width,
            screen_height,
        })
    }

    pub fn screen_dimensions(&self) -> (u16, u16) {
        (self.screen_width, self.screen_height)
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
