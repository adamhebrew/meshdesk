//! 远控视口完整键鼠与 IME 输入归一化引擎（无网络/运行时依赖）。
//!
//! - 完整映射 `egui::Key`（字母/数字/功能键/方向键/符号键）与修饰键（`Shift`/`Ctrl`/`Alt`/`Meta`）；
//! - 支持 `Smart`（macOS Command ↔ 远端 Control 智能映射）与 `Raw` 两种模式；
//! - 支持 IME 组合态防泄露（Preedit 期间拦截按键按下，Commit 后直通 `InputEvent::Text`），在聊天框等组件聚焦时自动让出键盘并释放修饰键；
//! - 追踪拖拽按键与窗口失焦状态，画布外松开鼠标仍下发释放，窗口失焦自动下发 `ReleaseAll` 杜绝卡键。

use eframe::egui::{self, Vec2};
use meshdesk_proto::{InputEvent, KeyCode, MouseButtonKind};

use crate::state::session::SessionKeymapMode;

/// 单会话跨帧输入状态追踪器（防拖拽卡键、防修饰键卡键、失焦自动全释放）。
#[derive(Debug, Default)]
pub struct ViewportInputTracker {
    buttons_down: [bool; 3],
    mods_down: [bool; 4], // [shift, ctrl, alt, meta]
    was_focused: bool,
    was_keyboard_active: bool,
    ime_composing: bool,
}

impl ViewportInputTracker {
    pub fn reset_if_needed(&mut self, inputs_out: &mut Vec<InputEvent>) {
        self.ime_composing = false;
        if self.buttons_down.iter().any(|&b| b) || self.mods_down.iter().any(|&m| m) {
            self.buttons_down = [false; 3];
            self.mods_down = [false; 4];
            inputs_out.push(InputEvent::ReleaseAll);
        }
    }

    /// 采集当前帧的鼠标移动、按键（含画布外释放）、滚轮与键盘/IME 事件。
    pub fn collect(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        pointer_active: bool,
        keyboard_active: bool,
        keymap_mode: SessionKeymapMode,
        inputs_out: &mut Vec<InputEvent>,
    ) {
        let focused = ui.input(|i| i.focused);
        if self.was_focused && !focused {
            self.reset_if_needed(inputs_out);
            self.was_focused = false;
            self.was_keyboard_active = false;
            return;
        }
        self.was_focused = focused;

        self.collect_pointer(ui, rect, pointer_active, inputs_out);
        let kb_now = keyboard_active && !ui.ctx().wants_keyboard_input();
        if kb_now {
            self.collect_keyboard(ui, keymap_mode, inputs_out);
        } else if self.was_keyboard_active {
            // 聊天框/工具栏输入接管键盘焦点时立即释放远端修饰键，杜绝卡键
            self.reset_if_needed(inputs_out);
        }
        self.was_keyboard_active = kb_now;
    }

    fn collect_pointer(
        &mut self,
        ui: &egui::Ui,
        rect: egui::Rect,
        pointer_active: bool,
        inputs_out: &mut Vec<InputEvent>,
    ) {
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            return;
        }
        let any_dragging = self.buttons_down.iter().any(|&b| b);
        ui.input(|i| {
            let pos = i.pointer.hover_pos().or_else(|| i.pointer.interact_pos());
            let in_rect = pos.is_some_and(|p| rect.contains(p));
            let mut normalized_pos = None;
            let mut move_emitted = false;
            if let Some(p) = pos
                && (in_rect || any_dragging)
            {
                let nx = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                let ny = ((p.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
                normalized_pos = Some((nx, ny));
                if i.pointer.delta() != Vec2::ZERO && (pointer_active || any_dragging) {
                    inputs_out.push(InputEvent::MouseMove { x: nx, y: ny });
                    move_emitted = true;
                }
            }

            let buttons = [
                (0usize, egui::PointerButton::Primary, MouseButtonKind::Left),
                (1usize, egui::PointerButton::Secondary, MouseButtonKind::Right),
                (2usize, egui::PointerButton::Middle, MouseButtonKind::Middle),
            ];
            for (idx, btn, kind) in buttons {
                if pointer_active && in_rect && i.pointer.button_pressed(btn) {
                    if !move_emitted
                        && let Some((nx, ny)) = normalized_pos
                    {
                        inputs_out.push(InputEvent::MouseMove { x: nx, y: ny });
                        move_emitted = true;
                    }
                    self.buttons_down[idx] = true;
                    inputs_out.push(InputEvent::MouseButton {
                        button: kind,
                        pressed: true,
                    });
                }
                // 即使鼠标拖出画布外松开，也必须发送释放事件，杜绝远端鼠标左键卡死
                if self.buttons_down[idx] && i.pointer.button_released(btn) {
                    self.buttons_down[idx] = false;
                    inputs_out.push(InputEvent::MouseButton {
                        button: kind,
                        pressed: false,
                    });
                }
            }

            if pointer_active && in_rect {
                let scroll = i.smooth_scroll_delta;
                if scroll.x.abs() > 0.1 || scroll.y.abs() > 0.1 {
                    inputs_out.push(InputEvent::MouseWheel {
                        dx: scroll.x.round() as i32,
                        dy: scroll.y.round() as i32,
                    });
                }
            }
        });
    }

    fn collect_keyboard(
        &mut self,
        ui: &egui::Ui,
        keymap_mode: SessionKeymapMode,
        inputs_out: &mut Vec<InputEvent>,
    ) {
        ui.input(|i| {
            // 同步修饰键边沿变化（Shift / Ctrl / Alt / Meta）
            let (ctrl_now, meta_now) = match keymap_mode {
                SessionKeymapMode::Smart => (i.modifiers.ctrl || i.modifiers.mac_cmd, false),
                SessionKeymapMode::Raw => (i.modifiers.ctrl, i.modifiers.mac_cmd),
            };
            let next_mods = [i.modifiers.shift, ctrl_now, i.modifiers.alt, meta_now];
            let mod_keys = [
                KeyCode::Shift,
                KeyCode::Control,
                KeyCode::Alt,
                KeyCode::Meta,
            ];
            for idx in 0..4 {
                if next_mods[idx] != self.mods_down[idx] {
                    self.mods_down[idx] = next_mods[idx];
                    inputs_out.push(InputEvent::Key {
                        key: mod_keys[idx],
                        pressed: next_mods[idx],
                    });
                }
            }

            let shortcut_mod = ctrl_now || i.modifiers.alt || meta_now;
            let mut ime_committed_this_frame = false;
            for ev in &i.events {
                match ev {
                    egui::Event::Ime(ime_ev) => match ime_ev {
                        egui::ImeEvent::Enabled | egui::ImeEvent::Disabled => {
                            self.ime_composing = false;
                        }
                        egui::ImeEvent::Preedit(preedit) => {
                            self.ime_composing = !preedit.is_empty();
                        }
                        egui::ImeEvent::Commit(text) => {
                            self.ime_composing = false;
                            if !shortcut_mod && !text.is_empty() {
                                ime_committed_this_frame = true;
                                inputs_out.push(InputEvent::Text { text: text.clone() });
                            }
                        }
                    },
                    egui::Event::Key {
                        key,
                        pressed,
                        ..
                    } => {
                        if should_forward_key(self.ime_composing, *pressed)
                            && let Some(kc) = map_egui_key(*key)
                        {
                            inputs_out.push(InputEvent::Key {
                                key: kc,
                                pressed: *pressed,
                            });
                        }
                    }
                    egui::Event::Text(text)
                        if !shortcut_mod
                            && !text.is_empty()
                            && !self.ime_composing
                            && !ime_committed_this_frame =>
                    {
                        // 仅对非 ASCII（如 Emoji/未走 ImeEvent::Commit 的输入法）走 Text 直通，避免与 Key/Commit 重复
                        if !text.is_ascii() {
                            inputs_out.push(InputEvent::Text { text: text.clone() });
                        }
                    }
                    _ => {}
                }
            }
        });
    }
}

/// 将 `egui::Key` 映射为跨平台协议 `KeyCode`。
pub fn map_egui_key(key: egui::Key) -> Option<KeyCode> {
    use egui::Key;
    Some(match key {
        Key::A => KeyCode::Char('a'),
        Key::B => KeyCode::Char('b'),
        Key::C => KeyCode::Char('c'),
        Key::D => KeyCode::Char('d'),
        Key::E => KeyCode::Char('e'),
        Key::F => KeyCode::Char('f'),
        Key::G => KeyCode::Char('g'),
        Key::H => KeyCode::Char('h'),
        Key::I => KeyCode::Char('i'),
        Key::J => KeyCode::Char('j'),
        Key::K => KeyCode::Char('k'),
        Key::L => KeyCode::Char('l'),
        Key::M => KeyCode::Char('m'),
        Key::N => KeyCode::Char('n'),
        Key::O => KeyCode::Char('o'),
        Key::P => KeyCode::Char('p'),
        Key::Q => KeyCode::Char('q'),
        Key::R => KeyCode::Char('r'),
        Key::S => KeyCode::Char('s'),
        Key::T => KeyCode::Char('t'),
        Key::U => KeyCode::Char('u'),
        Key::V => KeyCode::Char('v'),
        Key::W => KeyCode::Char('w'),
        Key::X => KeyCode::Char('x'),
        Key::Y => KeyCode::Char('y'),
        Key::Z => KeyCode::Char('z'),
        Key::Num0 => KeyCode::Char('0'),
        Key::Num1 => KeyCode::Char('1'),
        Key::Num2 => KeyCode::Char('2'),
        Key::Num3 => KeyCode::Char('3'),
        Key::Num4 => KeyCode::Char('4'),
        Key::Num5 => KeyCode::Char('5'),
        Key::Num6 => KeyCode::Char('6'),
        Key::Num7 => KeyCode::Char('7'),
        Key::Num8 => KeyCode::Char('8'),
        Key::Num9 => KeyCode::Char('9'),
        Key::Minus => KeyCode::Char('-'),
        Key::Equals => KeyCode::Char('='),
        Key::OpenBracket => KeyCode::Char('['),
        Key::CloseBracket => KeyCode::Char(']'),
        Key::Backslash => KeyCode::Char('\\'),
        Key::Semicolon => KeyCode::Char(';'),
        Key::Quote => KeyCode::Char('\''),
        Key::Comma => KeyCode::Char(','),
        Key::Period => KeyCode::Char('.'),
        Key::Slash => KeyCode::Char('/'),
        Key::Backtick => KeyCode::Char('`'),
        Key::Enter => KeyCode::Enter,
        Key::Tab => KeyCode::Tab,
        Key::Backspace => KeyCode::Backspace,
        Key::Escape => KeyCode::Escape,
        Key::Space => KeyCode::Space,
        Key::ArrowLeft => KeyCode::Left,
        Key::ArrowRight => KeyCode::Right,
        Key::ArrowUp => KeyCode::Up,
        Key::ArrowDown => KeyCode::Down,
        Key::Home => KeyCode::Home,
        Key::End => KeyCode::End,
        Key::PageUp => KeyCode::PageUp,
        Key::PageDown => KeyCode::PageDown,
        Key::Delete => KeyCode::Delete,
        Key::Insert => KeyCode::Insert,
        Key::F1 => KeyCode::F(1),
        Key::F2 => KeyCode::F(2),
        Key::F3 => KeyCode::F(3),
        Key::F4 => KeyCode::F(4),
        Key::F5 => KeyCode::F(5),
        Key::F6 => KeyCode::F(6),
        Key::F7 => KeyCode::F(7),
        Key::F8 => KeyCode::F(8),
        Key::F9 => KeyCode::F(9),
        Key::F10 => KeyCode::F(10),
        Key::F11 => KeyCode::F(11),
        Key::F12 => KeyCode::F(12),
        _ => return None,
    })
}

/// IME 组合态期间拦截按键按下（防止拼音字母泄漏到远端），但放行抬起事件杜绝卡键。
pub fn should_forward_key(ime_composing: bool, pressed: bool) -> bool {
    !ime_composing || !pressed
}

/// 合并同一渲染帧内连续的 `MouseMove` 事件，仅保留最新坐标，同时严格保持与按键/滚轮的相对顺序。
pub fn coalesce_input_events(events: Vec<InputEvent>) -> Vec<InputEvent> {
    let mut out: Vec<InputEvent> = Vec::with_capacity(events.len());
    for ev in events {
        if matches!(ev, InputEvent::MouseMove { .. })
            && matches!(out.last(), Some(InputEvent::MouseMove { .. }))
        {
            *out.last_mut().expect("non-empty") = ev;
        } else {
            out.push(ev);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_egui_key_covers_alphanumeric_navigation_and_function_keys() {
        assert_eq!(map_egui_key(egui::Key::A), Some(KeyCode::Char('a')));
        assert_eq!(map_egui_key(egui::Key::Num9), Some(KeyCode::Char('9')));
        assert_eq!(map_egui_key(egui::Key::Enter), Some(KeyCode::Enter));
        assert_eq!(map_egui_key(egui::Key::Escape), Some(KeyCode::Escape));
        assert_eq!(map_egui_key(egui::Key::F12), Some(KeyCode::F(12)));
        assert_eq!(map_egui_key(egui::Key::Slash), Some(KeyCode::Char('/')));
    }

    #[test]
    fn ime_composing_blocks_key_down_but_allows_key_up() {
        assert!(should_forward_key(false, true));
        assert!(should_forward_key(false, false));
        assert!(!should_forward_key(true, true));
        assert!(should_forward_key(true, false));
    }

    #[test]
    fn reset_if_needed_emits_release_all_and_clears_ime_state() {
        let mut tracker = ViewportInputTracker {
            buttons_down: [false; 3],
            mods_down: [false, true, false, false],
            was_focused: true,
            was_keyboard_active: true,
            ime_composing: true,
        };
        let mut out = Vec::new();
        tracker.reset_if_needed(&mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0], InputEvent::ReleaseAll));
        assert!(!tracker.ime_composing);
        assert!(tracker.mods_down.iter().all(|&m| !m));
        // 幂等：再次调用不应重复下发 ReleaseAll
        tracker.reset_if_needed(&mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn coalesce_input_events_merges_adjacent_moves_preserving_order() {
        let events = vec![
            InputEvent::MouseMove { x: 0.1, y: 0.1 },
            InputEvent::MouseMove { x: 0.2, y: 0.2 },
            InputEvent::MouseButton {
                button: MouseButtonKind::Left,
                pressed: true,
            },
            InputEvent::MouseMove { x: 0.3, y: 0.3 },
            InputEvent::MouseMove { x: 0.4, y: 0.5 },
            InputEvent::MouseButton {
                button: MouseButtonKind::Left,
                pressed: false,
            },
        ];
        let merged = coalesce_input_events(events);
        assert_eq!(merged.len(), 4);
        assert!(matches!(merged[0], InputEvent::MouseMove { x, y } if (x - 0.2).abs() < 1e-6 && (y - 0.2).abs() < 1e-6));
        assert!(matches!(merged[1], InputEvent::MouseButton { pressed: true, .. }));
        assert!(matches!(merged[2], InputEvent::MouseMove { x, y } if (x - 0.4).abs() < 1e-6 && (y - 0.5).abs() < 1e-6));
        assert!(matches!(merged[3], InputEvent::MouseButton { pressed: false, .. }));
    }
}
