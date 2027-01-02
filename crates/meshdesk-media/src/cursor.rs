//! 被控端独立硬件光标位置与形态采集（Phase B2，零额外外部依赖）。
//!
//! - Windows：通过 `user32::GetCursorInfo` + `LoadCursorW` 系统标准句柄比对采集归一化位置、可见性与形态；
//! - macOS：通过 CoreGraphics `CGEventCreate` / `CGEventGetLocation` / `CGCursorIsVisible` 采集归一化位置与可见性；
//! - Linux / 其他平台：优雅返回 `None`，自动回退至画面内嵌光标；
//! - `CursorChangeFilter` 对位置微抖动与重复形态去重，空闲时零控制包发送。

use meshdesk_proto::CursorShapeKind;

use crate::input::MonitorBounds;

/// 被控端实时采集到的归一化光标快照。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostCursorSnapshot {
    pub x_norm: f32,
    pub y_norm: f32,
    pub visible: bool,
    pub shape: CursorShapeKind,
}

/// 将绝对屏幕坐标 `(abs_x, abs_y)` 归一化到当前活动显示器 `bounds` 的 `[0.0, 1.0]` 区间。
pub fn normalize_cursor_in_bounds(abs_x: f64, abs_y: f64, bounds: MonitorBounds) -> (f32, f32) {
    if !abs_x.is_finite() || !abs_y.is_finite() {
        return (0.0, 0.0);
    }
    let span_x = bounds.width.max(1).saturating_sub(1).max(1) as f64;
    let span_y = bounds.height.max(1).saturating_sub(1).max(1) as f64;
    let nx = ((abs_x - bounds.origin_x as f64) / span_x).clamp(0.0, 1.0) as f32;
    let ny = ((abs_y - bounds.origin_y as f64) / span_y).clamp(0.0, 1.0) as f32;
    (nx, ny)
}

/// 光标变化去重过滤器：仅当位置超过死区阈值、可见性变化或形态变化时才放行下发。
#[derive(Debug, Clone)]
pub struct CursorChangeFilter {
    last: Option<HostCursorSnapshot>,
    epsilon: f32,
}

impl Default for CursorChangeFilter {
    fn default() -> Self {
        Self::new(0.0005)
    }
}

impl CursorChangeFilter {
    pub fn new(epsilon: f32) -> Self {
        Self {
            last: None,
            epsilon: epsilon.max(0.0),
        }
    }

    pub fn reset(&mut self) {
        self.last = None;
    }

    /// 若新快照相对上次下发存在有效变化，则记录并返回归一化钳制后的快照；否则返回 `None`。
    pub fn filter(&mut self, next: HostCursorSnapshot) -> Option<HostCursorSnapshot> {
        if !next.x_norm.is_finite() || !next.y_norm.is_finite() {
            return None;
        }
        let clamped = HostCursorSnapshot {
            x_norm: next.x_norm.clamp(0.0, 1.0),
            y_norm: next.y_norm.clamp(0.0, 1.0),
            visible: next.visible,
            shape: next.shape,
        };
        if let Some(prev) = self.last {
            let pos_changed = (clamped.x_norm - prev.x_norm).abs() > self.epsilon
                || (clamped.y_norm - prev.y_norm).abs() > self.epsilon;
            if !pos_changed && clamped.visible == prev.visible && clamped.shape == prev.shape {
                return None;
            }
        }
        self.last = Some(clamped);
        Some(clamped)
    }
}

/// 采集当前平台被控端系统光标位置、可见性与形态（失败或不支持的平台返回 `None`）。
pub fn capture_host_cursor(bounds: MonitorBounds) -> Option<HostCursorSnapshot> {
    #[cfg(target_os = "windows")]
    {
        win_cursor::capture(bounds)
    }
    #[cfg(target_os = "macos")]
    {
        macos_cursor::capture(bounds)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = bounds;
        None
    }
}

#[cfg(target_os = "windows")]
mod win_cursor {
    use std::sync::OnceLock;

    use meshdesk_proto::CursorShapeKind;

    use super::{HostCursorSnapshot, normalize_cursor_in_bounds};
    use crate::input::MonitorBounds;

    const CURSOR_SHOWING: u32 = 0x0000_0001;

    const IDC_ARROW: usize = 32512;
    const IDC_IBEAM: usize = 32513;
    const IDC_WAIT: usize = 32514;
    const IDC_CROSS: usize = 32515;
    const IDC_SIZENWSE: usize = 32642;
    const IDC_SIZENESW: usize = 32643;
    const IDC_SIZEWE: usize = 32644;
    const IDC_SIZENS: usize = 32645;
    const IDC_SIZEALL: usize = 32646;
    const IDC_NO: usize = 32648;
    const IDC_HAND: usize = 32649;
    const IDC_APPSTARTING: usize = 32650;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct WinPoint {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct CursorInfo {
        cb_size: u32,
        flags: u32,
        h_cursor: isize,
        pt_screen_pos: WinPoint,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetCursorInfo(pci: *mut CursorInfo) -> i32;
        fn LoadCursorW(h_instance: isize, lp_cursor_name: *const u16) -> isize;
    }

    struct StandardCursors {
        pairs: [(isize, CursorShapeKind); 12],
    }

    fn standard_cursors() -> &'static StandardCursors {
        static CACHE: OnceLock<StandardCursors> = OnceLock::new();
        CACHE.get_or_init(|| {
            // SAFETY: LoadCursorW(0, MAKEINTRESOURCEW(id)) 为只读系统共享光标句柄查询，无需销毁。
            let load = |id: usize| unsafe { LoadCursorW(0, std::ptr::without_provenance(id)) };
            StandardCursors {
                pairs: [
                    (load(IDC_ARROW), CursorShapeKind::Default),
                    (load(IDC_IBEAM), CursorShapeKind::Text),
                    (load(IDC_HAND), CursorShapeKind::Pointer),
                    (load(IDC_SIZEALL), CursorShapeKind::Move),
                    (load(IDC_SIZENS), CursorShapeKind::ResizeNs),
                    (load(IDC_SIZEWE), CursorShapeKind::ResizeEw),
                    (load(IDC_SIZENESW), CursorShapeKind::ResizeNesw),
                    (load(IDC_SIZENWSE), CursorShapeKind::ResizeNwse),
                    (load(IDC_CROSS), CursorShapeKind::Crosshair),
                    (load(IDC_WAIT), CursorShapeKind::Wait),
                    (load(IDC_APPSTARTING), CursorShapeKind::Wait),
                    (load(IDC_NO), CursorShapeKind::NotAllowed),
                ],
            }
        })
    }

    fn map_hcursor(h_cursor: isize, visible: bool) -> CursorShapeKind {
        if !visible || h_cursor == 0 {
            return CursorShapeKind::Hidden;
        }
        for (handle, shape) in standard_cursors().pairs {
            if handle != 0 && handle == h_cursor {
                return shape;
            }
        }
        CursorShapeKind::Default
    }

    pub(super) fn capture(bounds: MonitorBounds) -> Option<HostCursorSnapshot> {
        let mut info = CursorInfo {
            cb_size: std::mem::size_of::<CursorInfo>() as u32,
            flags: 0,
            h_cursor: 0,
            pt_screen_pos: WinPoint::default(),
        };
        // SAFETY: `CursorInfo` 与 Win32 `CURSORINFO` ABI 完全一致且 `cb_size` 已正确设置。
        let ok = unsafe { GetCursorInfo(&raw mut info) };
        if ok == 0 {
            return None;
        }
        let visible = (info.flags & CURSOR_SHOWING) != 0;
        let (x_norm, y_norm) = normalize_cursor_in_bounds(
            info.pt_screen_pos.x as f64,
            info.pt_screen_pos.y as f64,
            bounds,
        );
        Some(HostCursorSnapshot {
            x_norm,
            y_norm,
            visible,
            shape: map_hcursor(info.h_cursor, visible),
        })
    }
}

#[cfg(target_os = "macos")]
mod macos_cursor {
    use core::ffi::c_void;

    use meshdesk_proto::CursorShapeKind;

    use super::{HostCursorSnapshot, normalize_cursor_in_bounds};
    use crate::input::MonitorBounds;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreate(source: *const c_void) -> *const c_void;
        fn CGEventGetLocation(event: *const c_void) -> CGPoint;
        fn CGCursorIsVisible() -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    pub(super) fn capture(bounds: MonitorBounds) -> Option<HostCursorSnapshot> {
        // SAFETY: CGEventCreate(null) 返回当前全局鼠标位置的只读事件对象，随后立即 CFRelease。
        unsafe {
            let ev = CGEventCreate(std::ptr::null());
            if ev.is_null() {
                return None;
            }
            let loc = CGEventGetLocation(ev);
            CFRelease(ev);
            let visible = CGCursorIsVisible();
            let (x_norm, y_norm) = normalize_cursor_in_bounds(loc.x, loc.y, bounds);
            Some(HostCursorSnapshot {
                x_norm,
                y_norm,
                visible,
                shape: if visible {
                    CursorShapeKind::Default
                } else {
                    CursorShapeKind::Hidden
                },
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_cursor_in_bounds_handles_multi_monitor_negative_origin_and_clamping() {
        let left = MonitorBounds {
            origin_x: -1920,
            origin_y: 100,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
        };
        assert_eq!(normalize_cursor_in_bounds(-1920.0, 100.0, left), (0.0, 0.0));
        assert_eq!(normalize_cursor_in_bounds(-1.0, 1179.0, left), (1.0, 1.0));
        assert_eq!(
            normalize_cursor_in_bounds(f64::NAN, f64::INFINITY, left),
            (0.0, 0.0)
        );
    }

    #[test]
    fn cursor_change_filter_dedups_idle_and_emits_on_move_or_shape_change() {
        let mut filter = CursorChangeFilter::new(0.001);
        let s0 = HostCursorSnapshot {
            x_norm: 0.5,
            y_norm: 0.5,
            visible: true,
            shape: CursorShapeKind::Default,
        };
        assert_eq!(filter.filter(s0), Some(s0));
        // 死区内微抖动应被过滤
        assert_eq!(
            filter.filter(HostCursorSnapshot {
                x_norm: 0.5004,
                y_norm: 0.4997,
                ..s0
            }),
            None
        );
        // 形态变化即便坐标未动也必须立即放行
        let text_cursor = HostCursorSnapshot {
            shape: CursorShapeKind::Text,
            ..s0
        };
        assert_eq!(filter.filter(text_cursor), Some(text_cursor));
        // 超出死区移动立即放行
        let moved = HostCursorSnapshot {
            x_norm: 0.62,
            y_norm: 0.31,
            ..text_cursor
        };
        assert_eq!(filter.filter(moved), Some(moved));
        // NaN 坐标被安全忽略
        assert_eq!(
            filter.filter(HostCursorSnapshot {
                x_norm: f32::NAN,
                ..moved
            }),
            None
        );
    }
}
