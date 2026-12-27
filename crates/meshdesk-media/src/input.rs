use std::collections::HashSet;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
#[cfg(not(target_os = "windows"))]
use enigo::Coordinate;
use enigo::{Axis, Button, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use meshdesk_proto::{InputEvent, KeyCode, MouseButtonKind, PlatformOs};
use tracing::debug;

/// 跨平台键位映射模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeymapMode {
    /// 智能模式：Windows/Linux ↔ macOS 互控时自动互换 `Control ↔ Meta(Cmd)`，同平台直通。
    #[default]
    Smart,
    /// 直通模式：不做修饰键互换，所有按键 1:1 透传。
    Raw,
}

impl KeymapMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::Smart => Self::Raw,
            Self::Raw => Self::Smart,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Smart => "智能键位",
            Self::Raw => "直通键位",
        }
    }
}

/// Windows ↔ macOS 四象限修饰键映射器。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrossPlatformKeyMapper {
    client_os: PlatformOs,
    host_os: PlatformOs,
    mode: KeymapMode,
}

impl CrossPlatformKeyMapper {
    pub fn new(client_os: PlatformOs, host_os: PlatformOs, mode: KeymapMode) -> Self {
        Self {
            client_os,
            host_os,
            mode,
        }
    }

    /// 是否处于 macOS 与非 macOS（Windows/Linux）跨平台互控场景。
    pub fn is_cross_macos_pair(&self) -> bool {
        matches!(
            (self.client_os, self.host_os),
            (PlatformOs::Macos, PlatformOs::Windows | PlatformOs::Linux)
                | (PlatformOs::Windows | PlatformOs::Linux, PlatformOs::Macos)
        )
    }

    pub fn client_os(&self) -> PlatformOs {
        self.client_os
    }

    pub fn host_os(&self) -> PlatformOs {
        self.host_os
    }

    /// 是否实际启用了 Control ↔ Meta 互换。
    pub fn swaps_ctrl_meta(&self) -> bool {
        self.mode == KeymapMode::Smart && self.is_cross_macos_pair()
    }

    /// 将主控端按键映射为目标被控端按键。
    pub fn map_key(&self, key: KeyCode) -> KeyCode {
        if !self.swaps_ctrl_meta() {
            return key;
        }
        match key {
            KeyCode::Control => KeyCode::Meta,
            KeyCode::Meta => KeyCode::Control,
            other => other,
        }
    }
}

/// 远控视口画面缩放模式（纯客户端用户态渲染，不修改被控端系统分辨率）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewScaleMode {
    /// 自适应模式：等比缩放并居中显示完整画面（窗口宽高比不一致时自动留黑边）。
    #[default]
    Adaptive,
    /// 原始 1:1 模式：按远端帧原始物理像素居中显示（窗口小于远端帧时自动等比缩小以防裁切）。
    Original1x,
}

impl ViewScaleMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::Adaptive => Self::Original1x,
            Self::Original1x => Self::Adaptive,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Adaptive => "自适应",
            Self::Original1x => "原始1:1",
        }
    }
}

/// 视口内居中渲染后的有效画面矩形（与渲染缓冲及鼠标事件共享同一物理像素坐标系）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportRect {
    pub offset_x: f32,
    pub offset_y: f32,
    pub draw_w: f32,
    pub draw_h: f32,
}

/// 按指定 `ViewScaleMode` 计算远端帧缓冲在当前视口中的居中渲染区域。
/// 任一维度为 0 时返回 `None`。
pub fn compute_viewport_rect(
    view_size: (usize, usize),
    buf_size: (usize, usize),
    mode: ViewScaleMode,
) -> Option<ViewportRect> {
    let (view_w, view_h) = view_size;
    let (buf_w, buf_h) = buf_size;
    if view_w == 0 || view_h == 0 || buf_w == 0 || buf_h == 0 {
        return None;
    }
    let vw = view_w as f64;
    let vh = view_h as f64;
    let bw = buf_w as f64;
    let bh = buf_h as f64;
    let fit_scale = (vw / bw).min(vh / bh);
    let scale = match mode {
        ViewScaleMode::Adaptive => fit_scale,
        ViewScaleMode::Original1x => fit_scale.min(1.0),
    };
    let draw_w = bw * scale;
    let draw_h = bh * scale;
    let offset_x = (vw - draw_w) * 0.5;
    let offset_y = (vh - draw_h) * 0.5;
    Some(ViewportRect {
        offset_x: offset_x as f32,
        offset_y: offset_y as f32,
        draw_w: draw_w as f32,
        draw_h: draw_h as f32,
    })
}

/// 按自适应等比居中模式计算远端帧缓冲在当前视口中的渲染区域。
pub fn compute_aspect_ratio_viewport(
    view_size: (usize, usize),
    buf_size: (usize, usize),
) -> Option<ViewportRect> {
    compute_viewport_rect(view_size, buf_size, ViewScaleMode::Adaptive)
}

/// 将主控窗口视口物理坐标 `(mx, my)` 按 `ViewScaleMode` 逆投影为远端画面归一化坐标 `[0.0, 1.0]`。
/// - `clamp_letterbox = false`（非拖拽悬停）：光标位于窗口外或上下/左右黑边时返回 `None`，避免误触远端；
/// - `clamp_letterbox = true`（按住拖拽中）：光标移入黑边或窗口外时钳制到 `0.0..=1.0` 最近边缘，保证拖选与拖窗顺滑不中断。
pub fn map_viewport_cursor_to_normalized_with_mode(
    mx: f32,
    my: f32,
    view_size: (usize, usize),
    buf_size: (usize, usize),
    mode: ViewScaleMode,
    clamp_letterbox: bool,
) -> Option<(f32, f32)> {
    if !mx.is_finite() || !my.is_finite() {
        return None;
    }
    let vp = compute_viewport_rect(view_size, buf_size, mode)?;
    let rel_x = mx - vp.offset_x;
    let rel_y = my - vp.offset_y;
    if !clamp_letterbox && (rel_x < 0.0 || rel_y < 0.0 || rel_x > vp.draw_w || rel_y > vp.draw_h) {
        return None;
    }
    let denom_x = (vp.draw_w - 1.0).max(1.0);
    let denom_y = (vp.draw_h - 1.0).max(1.0);
    let nx = (rel_x / denom_x).clamp(0.0, 1.0);
    let ny = (rel_y / denom_y).clamp(0.0, 1.0);
    Some((nx, ny))
}

/// 将主控窗口视口坐标 `(mx, my)` 按自适应模式逆投影为远端画面归一化坐标 `[0.0, 1.0]`。
pub fn map_viewport_cursor_to_normalized(
    mx: f32,
    my: f32,
    view_size: (usize, usize),
    buf_size: (usize, usize),
    clamp_letterbox: bool,
) -> Option<(f32, f32)> {
    map_viewport_cursor_to_normalized_with_mode(
        mx,
        my,
        view_size,
        buf_size,
        ViewScaleMode::Adaptive,
        clamp_letterbox,
    )
}

/// 视口黑边（letterbox / pillarbox）填充背景色（`0x00RRGGBB`）。
pub const VIEWPORT_LETTERBOX_BG: u32 = 0x000E_1015;

/// 将解码后的 `0x00RRGGBB` 帧缓冲按 `compute_viewport_rect` 精确 blit 到 `softbuffer` 目标像素缓冲，
/// 与 `map_viewport_cursor_to_normalized_with_mode` 共享唯一几何不变量，保证像素显示与光标命中零漂移。
pub fn blit_xrgb_to_surface(
    src: &[u32],
    src_size: (usize, usize),
    dst: &mut [u32],
    dst_size: (usize, usize),
    mode: ViewScaleMode,
) -> Option<ViewportRect> {
    let (src_w, src_h) = src_size;
    let (dst_w, dst_h) = dst_size;
    let vp = compute_viewport_rect(dst_size, src_size, mode)?;
    if src.len() < src_w.checked_mul(src_h)? || dst.len() < dst_w.checked_mul(dst_h)? {
        return None;
    }

    let ox = (vp.offset_x.round().max(0.0) as usize).min(dst_w.saturating_sub(1));
    let oy = (vp.offset_y.round().max(0.0) as usize).min(dst_h.saturating_sub(1));
    let max_dw = dst_w.saturating_sub(ox);
    let max_dh = dst_h.saturating_sub(oy);
    let dw = (vp.draw_w.round().max(1.0) as usize).min(max_dw);
    let dh = (vp.draw_h.round().max(1.0) as usize).min(max_dh);
    if dw == 0 || dh == 0 {
        return Some(vp);
    }

    // 仅填充黑边区域，避免对有效画面区域做无意义的二次清屏
    if oy > 0 {
        dst[..oy * dst_w].fill(VIEWPORT_LETTERBOX_BG);
    }
    if oy + dh < dst_h {
        dst[(oy + dh) * dst_w..dst_h * dst_w].fill(VIEWPORT_LETTERBOX_BG);
    }
    if ox > 0 || ox + dw < dst_w {
        for y in oy..(oy + dh) {
            let row_start = y * dst_w;
            if ox > 0 {
                dst[row_start..row_start + ox].fill(VIEWPORT_LETTERBOX_BG);
            }
            if ox + dw < dst_w {
                dst[row_start + ox + dw..row_start + dst_w].fill(VIEWPORT_LETTERBOX_BG);
            }
        }
    }

    if dw == src_w && dh == src_h {
        // 1:1 零缩放快速路径：逐行 memcpy
        for y in 0..dh {
            let src_row = &src[y * src_w..(y + 1) * src_w];
            let dst_off = (oy + y) * dst_w + ox;
            dst[dst_off..dst_off + dw].copy_from_slice(src_row);
        }
    } else {
        let x_map: Vec<usize> = (0..dw)
            .map(|dx| (((dx as u64 * src_w as u64) / dw as u64) as usize).min(src_w - 1))
            .collect();
        for dy in 0..dh {
            let sy = (((dy as u64 * src_h as u64) / dh as u64) as usize).min(src_h - 1);
            let src_row = &src[sy * src_w..(sy + 1) * src_w];
            let dst_off = (oy + dy) * dst_w + ox;
            let dst_row = &mut dst[dst_off..dst_off + dw];
            for (dst_px, &sx) in dst_row.iter_mut().zip(&x_map) {
                *dst_px = src_row[sx];
            }
        }
    }

    Some(vp)
}

/// 将主控端 framebuffer 内的像素坐标精确归一化到 `[0.0, 1.0]`（覆盖 `[0, width-1]` 全范围并防御 NaN/Inf）。
pub fn normalize_window_cursor(mx: f32, my: f32, buf_w: usize, buf_h: usize) -> (f32, f32) {
    let denom_x = buf_w.saturating_sub(1).max(1) as f32;
    let denom_y = buf_h.saturating_sub(1).max(1) as f32;
    let nx = if mx.is_finite() {
        (mx / denom_x).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let ny = if my.is_finite() {
        (my / denom_y).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (nx, ny)
}

/// 高频鼠标移动合并器：
/// - 限制 `MouseMove` 发送频率（默认 18ms ≈ 55Hz）与微抖动死区，防止控制队列积压；
/// - 在点击/松开/滚轮前调用 `flush_pending()` 强制刷出最新坐标，确保拖拽与点击像素级准确。
#[derive(Debug, Clone)]
pub struct MouseCoalescer {
    min_interval: Duration,
    epsilon: f32,
    last_sent: Option<(f32, f32)>,
    last_sent_at: Option<Instant>,
    pending: Option<(f32, f32)>,
}

impl Default for MouseCoalescer {
    fn default() -> Self {
        Self::new(Duration::from_millis(18), 0.0008)
    }
}

impl MouseCoalescer {
    pub fn new(min_interval: Duration, epsilon: f32) -> Self {
        Self {
            min_interval,
            epsilon,
            last_sent: None,
            last_sent_at: None,
            pending: None,
        }
    }

    fn differs(&self, x: f32, y: f32) -> bool {
        match self.last_sent {
            Some((px, py)) => (x - px).abs() > self.epsilon || (y - py).abs() > self.epsilon,
            None => true,
        }
    }

    /// 输入最新归一化坐标：满足间隔或首次移动时立即返回待发坐标，否则暂存等待合并。
    pub fn on_move(&mut self, x: f32, y: f32, now: Instant) -> Option<(f32, f32)> {
        let nx = if x.is_finite() {
            x.clamp(0.0, 1.0)
        } else {
            return None;
        };
        let ny = if y.is_finite() {
            y.clamp(0.0, 1.0)
        } else {
            return None;
        };
        if !self.differs(nx, ny) {
            return None;
        }
        let interval_ready = self
            .last_sent_at
            .is_none_or(|t| now.saturating_duration_since(t) >= self.min_interval);
        if interval_ready {
            self.last_sent = Some((nx, ny));
            self.last_sent_at = Some(now);
            self.pending = None;
            Some((nx, ny))
        } else {
            self.pending = Some((nx, ny));
            None
        }
    }

    /// 在鼠标按下/松开或滚轮事件前调用，确保挂起的最新坐标先于按键发出。
    pub fn flush_pending(&mut self, now: Instant) -> Option<(f32, f32)> {
        let (nx, ny) = self.pending.take()?;
        if !self.differs(nx, ny) {
            return None;
        }
        self.last_sent = Some((nx, ny));
        self.last_sent_at = Some(now);
        Some((nx, ny))
    }

    /// 窗口失焦或切屏时重置状态。
    pub fn reset(&mut self) {
        self.last_sent = None;
        self.last_sent_at = None;
        self.pending = None;
    }
}

/// 跨平台滚轮归一化器（小数残差累加 + 方向统一 + 防滚飞限幅）。
/// - `winit` 向上滚动返回正 `dy`，而 `enigo 0.6` 约定 `scroll(n, Axis::Vertical)` 负值向上、正值向下；
/// - macOS 触控板/鼠标高频率细粒度增量通过缩放与残差累加避免慢滚丢失或快滚飞页。
#[derive(Debug, Clone)]
pub struct ScrollNormalizer {
    acc_x: f32,
    acc_y: f32,
    max_step: i32,
}

impl Default for ScrollNormalizer {
    fn default() -> Self {
        Self {
            acc_x: 0.0,
            acc_y: 0.0,
            max_step: 6,
        }
    }
}

impl ScrollNormalizer {
    pub fn reset(&mut self) {
        self.acc_x = 0.0;
        self.acc_y = 0.0;
    }

    /// 将窗口事件原始滚轮增量转换为 `enigo::scroll` 整数步长。
    pub fn normalize(
        &mut self,
        raw_dx: f32,
        raw_dy: f32,
        client_os: PlatformOs,
        host_os: PlatformOs,
    ) -> Option<(i32, i32)> {
        if !raw_dx.is_finite() || !raw_dy.is_finite() {
            return None;
        }
        let scale = match (client_os, host_os) {
            // macOS 触控板事件频次高且增量大，向 Windows/Linux 转发时温和缩放防止滚飞
            (PlatformOs::Macos, PlatformOs::Windows | PlatformOs::Linux) => 0.45,
            (PlatformOs::Macos, PlatformOs::Macos) => 0.6,
            // Windows 滚轮向 macOS 转发时适度放大，让逐格滚动手感自然
            (PlatformOs::Windows | PlatformOs::Linux, PlatformOs::Macos) => 1.5,
            _ => 1.0,
        };
        // winit 向上为正、enigo 垂直向上为负，统一翻转 Y 轴符号
        self.acc_x += raw_dx * scale;
        self.acc_y += -raw_dy * scale;

        let out_x = self.acc_x.trunc() as i32;
        let out_y = self.acc_y.trunc() as i32;
        self.acc_x -= out_x as f32;
        self.acc_y -= out_y as f32;

        let clamped_x = out_x.clamp(-self.max_step, self.max_step);
        let clamped_y = out_y.clamp(-self.max_step, self.max_step);
        if clamped_x == 0 && clamped_y == 0 {
            None
        } else {
            Some((clamped_x, clamped_y))
        }
    }
}

/// 活动显示器的虚拟桌面坐标边界（含多屏原点偏移与 DPI 缩放系数）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorBounds {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u16,
    pub height: u16,
    pub scale_factor: f32,
}

impl MonitorBounds {
    pub fn primary_fallback(width: u16, height: u16) -> Self {
        Self {
            origin_x: 0,
            origin_y: 0,
            width: width.max(1),
            height: height.max(1),
            scale_factor: 1.0,
        }
    }

    /// 将 `[0.0, 1.0]` 归一化坐标精确映射为当前活动显示器的绝对桌面坐标，
    /// 正确叠加副屏原点 `(origin_x, origin_y)`（支持左侧/上方负坐标显示器）并防御 `NaN/Inf`。
    pub fn map_normalized_to_abs(&self, x: f32, y: f32) -> (i32, i32) {
        let nx = if x.is_finite() {
            x.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let ny = if y.is_finite() {
            y.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let max_x = self.width.max(1).saturating_sub(1) as f32;
        let max_y = self.height.max(1).saturating_sub(1) as f32;
        let abs_x = self.origin_x.saturating_add((nx * max_x).round() as i32);
        let abs_y = self.origin_y.saturating_add((ny * max_y).round() as i32);
        (abs_x, abs_y)
    }
}

/// Windows 虚拟桌面矩形（`SM_X/Y/CX/CYVIRTUALSCREEN`，支持多屏及负原点坐标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktopRect {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: i32,
    pub height: i32,
}

/// 将虚拟桌面绝对像素坐标映射为 Windows `SendInput` 所需的 `0..=65535` 归一化坐标
///（配合 `MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`）。
pub fn map_abs_to_windows_virtual_desktop(
    abs_x: i32,
    abs_y: i32,
    vd: VirtualDesktopRect,
) -> (i32, i32) {
    let span_x = (vd.width - 1).max(1) as i64;
    let span_y = (vd.height - 1).max(1) as i64;
    let rel_x = (abs_x as i64 - vd.origin_x as i64).clamp(0, span_x);
    let rel_y = (abs_y as i64 - vd.origin_y as i64).clamp(0, span_y);
    let dx = ((rel_x * 65535 + span_x / 2) / span_x) as i32;
    let dy = ((rel_y * 65535 + span_y / 2) / span_y) as i32;
    (dx, dy)
}

#[cfg(target_os = "windows")]
mod win_mouse {
    use super::{VirtualDesktopRect, map_abs_to_windows_virtual_desktop};
    use anyhow::{Result, anyhow};
    use tracing::{Level, debug, enabled};

    const INPUT_MOUSE: u32 = 0;
    const MOUSEEVENTF_MOVE: u32 = 0x0001;
    const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
    const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;

    const SM_XVIRTUALSCREEN: i32 = 76;
    const SM_YVIRTUALSCREEN: i32 = 77;
    const SM_CXVIRTUALSCREEN: i32 = 78;
    const SM_CYVIRTUALSCREEN: i32 = 79;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    struct Input {
        r#type: u32,
        mi: MouseInput,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
        fn GetCursorPos(lp_point: *mut Point) -> i32;
    }

    pub fn move_mouse_abs_virtual_desktop(abs_x: i32, abs_y: i32) -> Result<()> {
        // SAFETY: Win32 只读系统指标查询、标准 SendInput 绝对坐标注入与调试期 GetCursorPos 回读。
        unsafe {
            let vd = VirtualDesktopRect {
                origin_x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                origin_y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
                height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
            };
            if vd.width <= 0 || vd.height <= 0 {
                return Err(anyhow!("invalid Windows virtual desktop metrics"));
            }
            let (dx, dy) = map_abs_to_windows_virtual_desktop(abs_x, abs_y, vd);
            let input = Input {
                r#type: INPUT_MOUSE,
                mi: MouseInput {
                    dx,
                    dy,
                    mouse_data: 0,
                    dw_flags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dw_extra_info: 0,
                },
            };
            let sent = SendInput(1, &raw const input, std::mem::size_of::<Input>() as i32);
            if sent != 1 {
                return Err(anyhow!(
                    "SendInput virtual-desktop mouse move blocked (UIPI/secure desktop?)"
                ));
            }
            if enabled!(Level::DEBUG) {
                let mut got = Point { x: 0, y: 0 };
                let read_ok = GetCursorPos(&raw mut got) != 0;
                debug!(
                    abs_x,
                    abs_y,
                    vd_x = vd.origin_x,
                    vd_y = vd.origin_y,
                    vd_w = vd.width,
                    vd_h = vd.height,
                    dx,
                    dy,
                    read_ok,
                    got_x = got.x,
                    got_y = got.y,
                    "windows SendInput virtual-desktop mouse move"
                );
            }
            Ok(())
        }
    }
}

/// 追踪被控端当前处于按下状态的键鼠按键，用于异常断线时一键释放防止卡键。
#[derive(Debug, Default)]
pub struct PressedInputTracker {
    buttons: [bool; 3],
    keys: HashSet<KeyCode>,
}

impl PressedInputTracker {
    fn button_index(button: MouseButtonKind) -> usize {
        match button {
            MouseButtonKind::Left => 0,
            MouseButtonKind::Right => 1,
            MouseButtonKind::Middle => 2,
        }
    }

    pub fn record_button(&mut self, button: MouseButtonKind, pressed: bool) {
        self.buttons[Self::button_index(button)] = pressed;
    }

    pub fn record_key(&mut self, key: KeyCode, pressed: bool) {
        if pressed {
            self.keys.insert(key);
        } else {
            self.keys.remove(&key);
        }
    }

    pub fn drain_held(&mut self) -> (Vec<MouseButtonKind>, Vec<KeyCode>) {
        let mut released_buttons = Vec::new();
        let all_buttons = [
            MouseButtonKind::Left,
            MouseButtonKind::Right,
            MouseButtonKind::Middle,
        ];
        for (idx, kind) in all_buttons.into_iter().enumerate() {
            if self.buttons[idx] {
                self.buttons[idx] = false;
                released_buttons.push(kind);
            }
        }
        let released_keys: Vec<KeyCode> = self.keys.drain().collect();
        (released_buttons, released_keys)
    }
}

/// 基于 `enigo` 的跨平台键鼠输入注入器（Windows / macOS）：
/// - 支持多显示器原点偏移（切到副屏时鼠标精确落在该副屏区域）；
/// - 追踪已按下的键鼠状态，`Drop` 或显式调用 `release_all()` 时自动释放，杜绝断线卡键。
pub struct InputInjector {
    enigo: Enigo,
    bounds: MonitorBounds,
    pressed: PressedInputTracker,
}

impl InputInjector {
    pub fn new(screen_width: u16, screen_height: u16) -> Result<Self> {
        Self::new_with_bounds(MonitorBounds::primary_fallback(screen_width, screen_height))
    }

    pub fn new_with_bounds(bounds: MonitorBounds) -> Result<Self> {
        let enigo = Enigo::new(&Settings::default())
            .map_err(|e| anyhow!("failed to initialize input injector: {e}"))?;
        Ok(Self {
            enigo,
            bounds,
            pressed: PressedInputTracker::default(),
        })
    }

    pub fn update_screen_size(&mut self, width: u16, height: u16) {
        self.bounds.width = width.max(1);
        self.bounds.height = height.max(1);
    }

    pub fn update_bounds(&mut self, bounds: MonitorBounds) {
        self.bounds = bounds;
    }

    /// 释放所有尚未抬起的鼠标键与键盘键（会话断开或切换模式时调用）。
    pub fn release_all(&mut self) {
        let (buttons, keys) = self.pressed.drain_held();
        for button in buttons {
            let btn = map_mouse_button(button);
            let _ = self.enigo.button(btn, Direction::Release);
        }
        for key in keys {
            if let Some(mapped) = map_key(key) {
                let _ = self.enigo.key(mapped, Direction::Release);
            }
        }
    }

    pub fn apply(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::MouseMove { x, y } => {
                let (abs_x, abs_y) = self.bounds.map_normalized_to_abs(x, y);
                debug!(
                    nx = x,
                    ny = y,
                    abs_x,
                    abs_y,
                    origin_x = self.bounds.origin_x,
                    origin_y = self.bounds.origin_y,
                    w = self.bounds.width,
                    h = self.bounds.height,
                    scale = self.bounds.scale_factor,
                    "injecting absolute mouse move"
                );
                #[cfg(target_os = "windows")]
                {
                    win_mouse::move_mouse_abs_virtual_desktop(abs_x, abs_y)?;
                }
                #[cfg(not(target_os = "windows"))]
                {
                    self.enigo
                        .move_mouse(abs_x, abs_y, Coordinate::Abs)
                        .map_err(|e| anyhow!("move_mouse failed: {e}"))?;
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                self.pressed.record_button(button, pressed);
                let btn = map_mouse_button(button);
                let dir = if pressed {
                    Direction::Press
                } else {
                    Direction::Release
                };
                self.enigo
                    .button(btn, dir)
                    .map_err(|e| anyhow!("mouse button failed: {e}"))?;
            }
            InputEvent::MouseWheel { dx, dy } => {
                if dy != 0 {
                    self.enigo
                        .scroll(dy, Axis::Vertical)
                        .map_err(|e| anyhow!("vertical scroll failed: {e}"))?;
                }
                if dx != 0 {
                    self.enigo
                        .scroll(dx, Axis::Horizontal)
                        .map_err(|e| anyhow!("horizontal scroll failed: {e}"))?;
                }
            }
            InputEvent::Key { key, pressed } => {
                self.pressed.record_key(key, pressed);
                if let Some(mapped) = map_key(key) {
                    let dir = if pressed {
                        Direction::Press
                    } else {
                        Direction::Release
                    };
                    self.enigo
                        .key(mapped, dir)
                        .map_err(|e| anyhow!("key inject failed: {e}"))?;
                }
            }
        }
        Ok(())
    }
}

impl Drop for InputInjector {
    fn drop(&mut self) {
        self.release_all();
    }
}

fn map_mouse_button(button: MouseButtonKind) -> Button {
    match button {
        MouseButtonKind::Left => Button::Left,
        MouseButtonKind::Right => Button::Right,
        MouseButtonKind::Middle => Button::Middle,
    }
}

fn map_key(code: KeyCode) -> Option<Key> {
    Some(match code {
        KeyCode::Char(c) => Key::Unicode(c),
        KeyCode::Enter => Key::Return,
        KeyCode::Tab => Key::Tab,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Escape => Key::Escape,
        KeyCode::Space => Key::Space,
        KeyCode::Left => Key::LeftArrow,
        KeyCode::Right => Key::RightArrow,
        KeyCode::Up => Key::UpArrow,
        KeyCode::Down => Key::DownArrow,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Delete => Key::Delete,
        KeyCode::Shift => Key::Shift,
        KeyCode::Control => Key::Control,
        KeyCode::Alt => Key::Alt,
        KeyCode::Meta => Key::Meta,
        KeyCode::F(1) => Key::F1,
        KeyCode::F(2) => Key::F2,
        KeyCode::F(3) => Key::F3,
        KeyCode::F(4) => Key::F4,
        KeyCode::F(5) => Key::F5,
        KeyCode::F(6) => Key::F6,
        KeyCode::F(7) => Key::F7,
        KeyCode::F(8) => Key::F8,
        KeyCode::F(9) => Key::F9,
        KeyCode::F(10) => Key::F10,
        KeyCode::F(11) => Key::F11,
        KeyCode::F(12) => Key::F12,
        KeyCode::F(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_bounds_maps_primary_and_secondary_monitors_including_negative_origins() {
        let primary = MonitorBounds {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 2.0,
        };
        assert_eq!(primary.map_normalized_to_abs(0.0, 0.0), (0, 0));
        assert_eq!(primary.map_normalized_to_abs(1.0, 1.0), (1919, 1079));

        // 右侧副屏（原点 x=1920）
        let right = MonitorBounds {
            origin_x: 1920,
            origin_y: 0,
            width: 2560,
            height: 1440,
            scale_factor: 1.5,
        };
        assert_eq!(right.map_normalized_to_abs(0.0, 0.0), (1920, 0));
        assert_eq!(right.map_normalized_to_abs(0.5, 0.5), (3200, 720));
        assert_eq!(right.map_normalized_to_abs(1.0, 1.0), (4479, 1439));

        // 左侧副屏（负原点 x=-1920, y=120）以及越界/NaN 防御
        let left = MonitorBounds {
            origin_x: -1920,
            origin_y: 120,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
        };
        assert_eq!(left.map_normalized_to_abs(0.0, 0.0), (-1920, 120));
        assert_eq!(left.map_normalized_to_abs(1.0, 1.0), (-1, 1199));
        assert_eq!(left.map_normalized_to_abs(-0.5, 2.0), (-1920, 1199));
        assert_eq!(left.map_normalized_to_abs(f32::NAN, f32::INFINITY), (-1920, 120));
    }

    #[test]
    fn pressed_input_tracker_drains_all_held_keys_and_buttons_on_disconnect() {
        let mut tracker = PressedInputTracker::default();
        tracker.record_button(MouseButtonKind::Left, true);
        tracker.record_button(MouseButtonKind::Right, true);
        tracker.record_button(MouseButtonKind::Right, false);
        tracker.record_key(KeyCode::Control, true);
        tracker.record_key(KeyCode::Shift, true);
        tracker.record_key(KeyCode::Char('c'), true);
        tracker.record_key(KeyCode::Char('c'), false);

        let (buttons, keys) = tracker.drain_held();
        assert_eq!(buttons, vec![MouseButtonKind::Left]);
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(&KeyCode::Control));
        assert!(keys.contains(&KeyCode::Shift));

        // 再次 drain 应为空
        let (b2, k2) = tracker.drain_held();
        assert!(b2.is_empty());
        assert!(k2.is_empty());
    }

    #[test]
    fn cross_platform_key_mapper_handles_all_four_quadrants_and_raw_mode() {
        let mac_to_win = CrossPlatformKeyMapper::new(
            PlatformOs::Macos,
            PlatformOs::Windows,
            KeymapMode::Smart,
        );
        assert!(mac_to_win.swaps_ctrl_meta());
        assert_eq!(mac_to_win.map_key(KeyCode::Meta), KeyCode::Control);
        assert_eq!(mac_to_win.map_key(KeyCode::Control), KeyCode::Meta);
        assert_eq!(mac_to_win.map_key(KeyCode::Alt), KeyCode::Alt);
        assert_eq!(mac_to_win.map_key(KeyCode::Char('c')), KeyCode::Char('c'));

        let win_to_mac = CrossPlatformKeyMapper::new(
            PlatformOs::Windows,
            PlatformOs::Macos,
            KeymapMode::Smart,
        );
        assert!(win_to_mac.swaps_ctrl_meta());
        assert_eq!(win_to_mac.map_key(KeyCode::Control), KeyCode::Meta);
        assert_eq!(win_to_mac.map_key(KeyCode::Meta), KeyCode::Control);

        let win_to_win = CrossPlatformKeyMapper::new(
            PlatformOs::Windows,
            PlatformOs::Windows,
            KeymapMode::Smart,
        );
        assert!(!win_to_win.swaps_ctrl_meta());
        assert_eq!(win_to_win.map_key(KeyCode::Control), KeyCode::Control);

        let mac_to_mac = CrossPlatformKeyMapper::new(
            PlatformOs::Macos,
            PlatformOs::Macos,
            KeymapMode::Smart,
        );
        assert!(!mac_to_mac.swaps_ctrl_meta());
        assert_eq!(mac_to_mac.map_key(KeyCode::Meta), KeyCode::Meta);

        let raw = CrossPlatformKeyMapper::new(
            PlatformOs::Macos,
            PlatformOs::Windows,
            KeymapMode::Raw,
        );
        assert!(!raw.swaps_ctrl_meta());
        assert_eq!(raw.map_key(KeyCode::Meta), KeyCode::Meta);
        assert_eq!(raw.map_key(KeyCode::Control), KeyCode::Control);
    }

    #[test]
    fn mouse_coalescer_throttles_moves_and_flushes_before_click() {
        let mut coalescer = MouseCoalescer::new(Duration::from_millis(20), 0.001);
        let t0 = Instant::now();

        assert_eq!(coalescer.on_move(0.1, 0.1, t0), Some((0.1, 0.1)));
        assert_eq!(
            coalescer.on_move(0.1004, 0.1002, t0 + Duration::from_millis(5)),
            None
        );
        assert_eq!(
            coalescer.on_move(0.3, 0.4, t0 + Duration::from_millis(5)),
            None
        );
        assert_eq!(
            coalescer.on_move(0.5, 0.6, t0 + Duration::from_millis(10)),
            None
        );
        assert_eq!(
            coalescer.flush_pending(t0 + Duration::from_millis(12)),
            Some((0.5, 0.6))
        );
        assert_eq!(
            coalescer.flush_pending(t0 + Duration::from_millis(13)),
            None
        );
        assert_eq!(
            coalescer.on_move(0.8, 0.9, t0 + Duration::from_millis(35)),
            Some((0.8, 0.9))
        );
    }

    #[test]
    fn scroll_normalizer_accumulates_fractional_deltas_and_clamps_spikes() {
        let mut norm = ScrollNormalizer::default();
        assert_eq!(
            norm.normalize(0.0, 1.0, PlatformOs::Macos, PlatformOs::Windows),
            None
        );
        assert_eq!(
            norm.normalize(0.0, 1.0, PlatformOs::Macos, PlatformOs::Windows),
            None
        );
        assert_eq!(
            norm.normalize(0.0, 1.0, PlatformOs::Macos, PlatformOs::Windows),
            Some((0, -1))
        );
        assert_eq!(
            norm.normalize(0.0, -50.0, PlatformOs::Windows, PlatformOs::Windows),
            Some((0, 6))
        );
    }

    #[test]
    fn normalize_window_cursor_reaches_exact_edges() {
        assert_eq!(normalize_window_cursor(0.0, 0.0, 1920, 1080), (0.0, 0.0));
        assert_eq!(
            normalize_window_cursor(1919.0, 1079.0, 1920, 1080),
            (1.0, 1.0)
        );
        assert_eq!(
            normalize_window_cursor(f32::NAN, -5.0, 1920, 1080),
            (0.0, 0.0)
        );
    }

    #[test]
    fn windows_virtual_desktop_mapping_covers_hidpi_and_negative_origin_monitors() {
        // 主屏 2560x1440 (0,0) + 左侧副屏 1920x1080 (-1920, 180) => 虚拟桌面宽 4480 高 1440
        let vd = VirtualDesktopRect {
            origin_x: -1920,
            origin_y: 0,
            width: 4480,
            height: 1440,
        };
        // 左侧副屏左上角映射到 0
        assert_eq!(map_abs_to_windows_virtual_desktop(-1920, 0, vd), (0, 0));
        // 主屏右下角映射到 65535
        assert_eq!(
            map_abs_to_windows_virtual_desktop(2559, 1439, vd),
            (65535, 65535)
        );
        // 主屏左上角 (0, 0) 位于虚拟桌面 x=1920/4479 处
        let (dx, dy) = map_abs_to_windows_virtual_desktop(0, 0, vd);
        assert!((dx - 28093).abs() <= 1, "unexpected dx={dx}");
        assert_eq!(dy, 0);

        // 越界坐标自动钳制到合法范围
        assert_eq!(map_abs_to_windows_virtual_desktop(-5000, -100, vd), (0, 0));
        assert_eq!(
            map_abs_to_windows_virtual_desktop(99999, 99999, vd),
            (65535, 65535)
        );
    }

    #[test]
    fn viewport_mapping_fixes_buf_ne_win_scale_and_reaches_all_four_corners() {
        // 复现实测场景：主控窗口 1920×1080 观看 2560×1440 原生流（0.75 倍缩放，无黑边）
        let view = (1920, 1080);
        let buf = (2560, 1440);
        let win_bounds = MonitorBounds {
            origin_x: 0,
            origin_y: 0,
            width: 2560,
            height: 1440,
            scale_factor: 1.5,
        };

        // 四角与中心精确覆盖（误差 <= 1px）
        let (nx0, ny0) = map_viewport_cursor_to_normalized(0.0, 0.0, view, buf, false).unwrap();
        assert_eq!(win_bounds.map_normalized_to_abs(nx0, ny0), (0, 0));

        let (nx1, ny1) =
            map_viewport_cursor_to_normalized(1919.0, 1079.0, view, buf, false).unwrap();
        assert_eq!(win_bounds.map_normalized_to_abs(nx1, ny1), (2559, 1439));

        let (nxc, nyc) =
            map_viewport_cursor_to_normalized(959.5, 539.5, view, buf, false).unwrap();
        let (cx, cy) = win_bounds.map_normalized_to_abs(nxc, nyc);
        assert!((cx - 1280).abs() <= 1 && (cy - 720).abs() <= 1);

        // 复现实拍「文件传输」位置（~14.8%, 33.7%）不再缩水为 0.75 倍
        let (nxf, nyf) =
            map_viewport_cursor_to_normalized(284.0, 364.0, view, buf, false).unwrap();
        assert!((nxf - 0.148).abs() < 0.002, "unexpected nxf={nxf}");
        assert!((nyf - 0.337).abs() < 0.002, "unexpected nyf={nyf}");
    }

    #[test]
    fn viewport_mapping_handles_top_bottom_letterbox_hover_ignore_and_drag_clamp() {
        // 16:10 MacBook Retina 全屏（1512×982 逻辑点）观看 16:9 Windows（2560×1440）
        // scale = 1512/2560 = 0.590625 => draw = 1512×850.5, offset_y = 65.75
        let view = (1512, 982);
        let buf = (2560, 1440);
        let vp = compute_aspect_ratio_viewport(view, buf).unwrap();
        assert!(vp.offset_x.abs() < 1e-3);
        assert!((vp.offset_y - 65.75).abs() < 1e-3);
        assert!((vp.draw_w - 1512.0).abs() < 1e-3);
        assert!((vp.draw_h - 850.5).abs() < 1e-3);

        // 非拖拽时移入顶部/底部黑边应忽略返回 None
        assert_eq!(
            map_viewport_cursor_to_normalized(756.0, 20.0, view, buf, false),
            None
        );
        assert_eq!(
            map_viewport_cursor_to_normalized(756.0, 960.0, view, buf, false),
            None
        );

        // 按住拖拽时移入黑边应钳制到远端顶边/底边
        let (tx, ty) = map_viewport_cursor_to_normalized(756.0, 20.0, view, buf, true).unwrap();
        assert!((tx - 0.5).abs() < 0.002 && ty == 0.0);
        let (bx, by) = map_viewport_cursor_to_normalized(756.0, 960.0, view, buf, true).unwrap();
        assert!((bx - 0.5).abs() < 0.002 && by == 1.0);

        // 有效画面左上与右下角精确落在 (0.0, 0.0) 与 (1.0, 1.0)
        assert_eq!(
            map_viewport_cursor_to_normalized(0.0, 65.75, view, buf, false),
            Some((0.0, 0.0))
        );
        let (rx, ry) =
            map_viewport_cursor_to_normalized(1511.0, 65.75 + 849.5, view, buf, false).unwrap();
        assert!((rx - 1.0).abs() < 1e-4 && (ry - 1.0).abs() < 1e-4);
    }

    #[test]
    fn viewport_mapping_handles_left_right_pillarbox_and_invalid_inputs() {
        // 21:9 带鱼屏（2560×1080）观看 16:9 远端（1920×1080）=> 左右各 320px 黑边
        let view = (2560, 1080);
        let buf = (1920, 1080);

        // 左右黑边非拖拽忽略、拖拽钳制
        assert_eq!(
            map_viewport_cursor_to_normalized(100.0, 540.0, view, buf, false),
            None
        );
        assert_eq!(
            map_viewport_cursor_to_normalized(2400.0, 540.0, view, buf, false),
            None
        );
        let (lx, _) = map_viewport_cursor_to_normalized(100.0, 540.0, view, buf, true).unwrap();
        assert_eq!(lx, 0.0);
        let (rx, _) = map_viewport_cursor_to_normalized(2400.0, 540.0, view, buf, true).unwrap();
        assert_eq!(rx, 1.0);

        // 有效区域边界精确直达
        assert_eq!(
            map_viewport_cursor_to_normalized(320.0, 0.0, view, buf, false),
            Some((0.0, 0.0))
        );
        assert_eq!(
            map_viewport_cursor_to_normalized(2239.0, 1079.0, view, buf, false),
            Some((1.0, 1.0))
        );

        // NaN / Inf / 零尺寸安全防御
        assert_eq!(
            map_viewport_cursor_to_normalized(f32::NAN, 100.0, view, buf, true),
            None
        );
        assert_eq!(
            map_viewport_cursor_to_normalized(100.0, f32::INFINITY, view, buf, false),
            None
        );
        assert_eq!(
            map_viewport_cursor_to_normalized(100.0, 100.0, (0, 1080), buf, true),
            None
        );
        assert_eq!(
            map_viewport_cursor_to_normalized(100.0, 100.0, view, (1920, 0), true),
            None
        );
    }

    #[test]
    fn end_to_end_macos_retina_and_windows_hidpi_negative_origin_pipeline() {
        // macOS Retina 被控端（逻辑尺寸 1512×982, scale=2.0）+ Windows 1280×720 窗口观看
        let mac_bounds = MonitorBounds {
            origin_x: 0,
            origin_y: 0,
            width: 1512,
            height: 982,
            scale_factor: 2.0,
        };
        // 视口 1280×720 观看 1512×982（高受限：scale = 720/982 => draw_w ≈ 1108.6, offset_x ≈ 85.7）
        let vp = compute_aspect_ratio_viewport((1280, 720), (1512, 982)).unwrap();
        let (nx, ny) = map_viewport_cursor_to_normalized(
            vp.offset_x + vp.draw_w * 0.5,
            vp.offset_y + vp.draw_h * 0.5,
            (1280, 720),
            (1512, 982),
            false,
        )
        .unwrap();
        let (mx, my) = mac_bounds.map_normalized_to_abs(nx, ny);
        assert!((mx - 756).abs() <= 1 && (my - 491).abs() <= 1);

        // Windows 负原点左侧副屏（-1920, 0, 1920×1080）+ 虚拟桌面 4480×1440
        let left_win = MonitorBounds {
            origin_x: -1920,
            origin_y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.25,
        };
        let vd = VirtualDesktopRect {
            origin_x: -1920,
            origin_y: 0,
            width: 4480,
            height: 1440,
        };
        let (nx0, ny0) =
            map_viewport_cursor_to_normalized(0.0, 0.0, (1280, 720), (1920, 1080), false).unwrap();
        let (ax, ay) = left_win.map_normalized_to_abs(nx0, ny0);
        assert_eq!((ax, ay), (-1920, 0));
        assert_eq!(map_abs_to_windows_virtual_desktop(ax, ay, vd), (0, 0));
    }

    #[test]
    fn view_scale_mode_original_1x_centers_without_upscaling_and_fits_when_smaller() {
        // 大视口（3024×1964 Retina 物理像素）观看 1920×1080 远端帧：Original1x 保持 1:1 居中不放大
        let vp = compute_viewport_rect((3024, 1964), (1920, 1080), ViewScaleMode::Original1x)
            .unwrap();
        assert!((vp.draw_w - 1920.0).abs() < 1e-3);
        assert!((vp.draw_h - 1080.0).abs() < 1e-3);
        assert!((vp.offset_x - 552.0).abs() < 1e-3);
        assert!((vp.offset_y - 442.0).abs() < 1e-3);

        // 黑边区域非拖拽返回 None，画幅四角精确命中 0.0 与 1.0
        assert_eq!(
            map_viewport_cursor_to_normalized_with_mode(
                100.0,
                100.0,
                (3024, 1964),
                (1920, 1080),
                ViewScaleMode::Original1x,
                false,
            ),
            None
        );
        let (x0, y0) = map_viewport_cursor_to_normalized_with_mode(
            552.0,
            442.0,
            (3024, 1964),
            (1920, 1080),
            ViewScaleMode::Original1x,
            false,
        )
        .unwrap();
        assert!(x0.abs() < 1e-4 && y0.abs() < 1e-4);

        let (x1, y1) = map_viewport_cursor_to_normalized_with_mode(
            552.0 + 1919.0,
            442.0 + 1079.0,
            (3024, 1964),
            (1920, 1080),
            ViewScaleMode::Original1x,
            false,
        )
        .unwrap();
        assert!((x1 - 1.0).abs() < 1e-4 && (y1 - 1.0).abs() < 1e-4);

        // 窗口小于远端帧时，Original1x 自动等比缩小至窗口内，避免裁切导致四角不可达
        let small = compute_viewport_rect((1280, 720), (2560, 1440), ViewScaleMode::Original1x)
            .unwrap();
        assert!((small.draw_w - 1280.0).abs() < 1e-3);
        assert!((small.draw_h - 720.0).abs() < 1e-3);
        assert!(small.offset_x.abs() < 1e-3);
        assert!(small.offset_y.abs() < 1e-3);
    }

    #[test]
    fn blit_xrgb_to_surface_and_cursor_mapping_share_exact_viewport_invariant() {
        // 构造带唯一角标的 4×2 远端帧
        let src: Vec<u32> = vec![
            0x00FF_0000, 0x0011_1111, 0x0022_2222, 0x0000_FF00,
            0x0000_00FF, 0x0033_3333, 0x0044_4444, 0x00FF_FF00,
        ];

        // 1) 自适应等比放大 + 上下黑边：视口 8×6 渲染 4×2 => scale=2 => draw=8×4, oy=1
        let mut dst = vec![0u32; 8 * 6];
        let vp = blit_xrgb_to_surface(&src, (4, 2), &mut dst, (8, 6), ViewScaleMode::Adaptive)
            .unwrap();
        assert!(vp.offset_x.abs() < 1e-3);
        assert!((vp.offset_y - 1.0).abs() < 1e-3);
        assert!((vp.draw_w - 8.0).abs() < 1e-3);
        assert!((vp.draw_h - 4.0).abs() < 1e-3);
        // 顶行与底行均为黑边背景色
        assert!(dst[..8].iter().all(|&p| p == VIEWPORT_LETTERBOX_BG));
        assert!(dst[5 * 8..6 * 8].iter().all(|&p| p == VIEWPORT_LETTERBOX_BG));
        // 四角像素与光标归一化映射严格对齐
        assert_eq!(dst[8], 0x00FF_0000);
        assert_eq!(dst[8 + 7], 0x0000_FF00);
        assert_eq!(dst[4 * 8], 0x0000_00FF);
        assert_eq!(dst[4 * 8 + 7], 0x00FF_FF00);
        let (ax0, ay0) = map_viewport_cursor_to_normalized_with_mode(
            0.0,
            1.0,
            (8, 6),
            (4, 2),
            ViewScaleMode::Adaptive,
            false,
        )
        .unwrap();
        assert!(ax0.abs() < 1e-4 && ay0.abs() < 1e-4);

        let (ax1, ay1) = map_viewport_cursor_to_normalized_with_mode(
            7.0,
            4.0,
            (8, 6),
            (4, 2),
            ViewScaleMode::Adaptive,
            false,
        )
        .unwrap();
        assert!((ax1 - 1.0).abs() < 1e-4 && (ay1 - 1.0).abs() < 1e-4);

        // 2) Original1x 1:1 居中路径：视口 8×6 渲染 4×2 => ox=2, oy=2, draw=4×2
        let mut dst_1x = vec![0u32; 8 * 6];
        let vp_1x = blit_xrgb_to_surface(
            &src,
            (4, 2),
            &mut dst_1x,
            (8, 6),
            ViewScaleMode::Original1x,
        )
        .unwrap();
        assert!((vp_1x.offset_x - 2.0).abs() < 1e-3);
        assert!((vp_1x.offset_y - 2.0).abs() < 1e-3);
        assert_eq!(dst_1x[2 * 8 + 2], 0x00FF_0000);
        assert_eq!(dst_1x[2 * 8 + 5], 0x0000_FF00);
        assert_eq!(dst_1x[3 * 8 + 2], 0x0000_00FF);
        assert_eq!(dst_1x[3 * 8 + 5], 0x00FF_FF00);
        assert_eq!(dst_1x[2 * 8 + 1], VIEWPORT_LETTERBOX_BG);
        assert_eq!(dst_1x[2 * 8 + 6], VIEWPORT_LETTERBOX_BG);
    }
}
