use anyhow::{Result, anyhow};
use meshdesk_proto::{InputEvent, KeyCode, MouseButtonKind};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};

/// 基于 `enigo` 的跨平台键鼠输入注入器（Windows / macOS）。
pub struct InputInjector {
    enigo: Enigo,
    screen_width: i32,
    screen_height: i32,
}

impl InputInjector {
    pub fn new(screen_width: u16, screen_height: u16) -> Result<Self> {
        let enigo = Enigo::new(&Settings::default())
            .map_err(|e| anyhow!("failed to initialize input injector: {e}"))?;
        Ok(Self {
            enigo,
            screen_width: screen_width.max(1) as i32,
            screen_height: screen_height.max(1) as i32,
        })
    }

    pub fn update_screen_size(&mut self, width: u16, height: u16) {
        self.screen_width = width.max(1) as i32;
        self.screen_height = height.max(1) as i32;
    }

    pub fn apply(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::MouseMove { x, y } => {
                let abs_x = (x.clamp(0.0, 1.0) * (self.screen_width - 1) as f32).round() as i32;
                let abs_y = (y.clamp(0.0, 1.0) * (self.screen_height - 1) as f32).round() as i32;
                self.enigo
                    .move_mouse(abs_x, abs_y, Coordinate::Abs)
                    .map_err(|e| anyhow!("move_mouse failed: {e}"))?;
            }
            InputEvent::MouseButton { button, pressed } => {
                let btn = match button {
                    MouseButtonKind::Left => Button::Left,
                    MouseButtonKind::Right => Button::Right,
                    MouseButtonKind::Middle => Button::Middle,
                };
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
