use std::collections::HashSet;

use anyhow::{Result, anyhow};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use meshdesk_proto::{InputEvent, KeyCode, MouseButtonKind};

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
                self.enigo
                    .move_mouse(abs_x, abs_y, Coordinate::Abs)
                    .map_err(|e| anyhow!("move_mouse failed: {e}"))?;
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
}
