//! 远控视频 GPU 纹理视口与键鼠事件归一化采集组件（严格遵循 `can_forward_input()` 门控）。

use eframe::egui::{self, Align2, Color32, CornerRadius, Margin, Sense, Stroke, Vec2};
use meshdesk_proto::{InputEvent, MouseButtonKind};

use crate::render::texture_presenter::VideoTexturePresenter;
use crate::state::actions::UiAction;
use crate::state::session::{RemoteSessionState, ViewportScaleMode};

use super::palette::UiTheme;

/// 渲染远控会话主视口，收集需下发到远端的 `InputEvent` 与状态动作。
pub fn render_session_viewport(
    ui: &mut egui::Ui,
    session: &RemoteSessionState,
    presenter: &VideoTexturePresenter,
    chat_draft: &mut String,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
    inputs_out: &mut Vec<InputEvent>,
) {
    let sid = session.id;

    if session.host_locked {
        ui.centered_and_justified(|ui| {
            theme.card_frame().show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(egui::RichText::new("被控端已锁屏或处于安全桌面").size(16.0).strong());
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(&session.status_banner)
                            .size(12.0)
                            .color(theme.text_muted),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("发送 WakeHost 唤醒并恢复画面").clicked() {
                            actions.push(UiAction::WakeSessionHost(sid));
                        }
                        if ui.button("发送 Ctrl+Alt+Del (SAS)").clicked() {
                            actions.push(UiAction::SendSessionSas(sid));
                        }
                    });
                });
            });
        });
        return;
    }

    let Some(tex_id) = presenter.texture_id() else {
        ui.centered_and_justified(|ui| {
            ui.vertical_centered(|ui| {
                ui.spinner();
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(&session.status_banner)
                        .size(13.0)
                        .color(theme.text_muted),
                );
            });
        });
        return;
    };

    let (fw, fh) = presenter.dimensions();
    let avail = ui.available_size();
    let draw_size = match session.scale_mode {
        ViewportScaleMode::Original => Vec2::new(fw as f32, fh as f32),
        ViewportScaleMode::Adaptive => {
            if fw == 0 || fh == 0 || avail.x <= 1.0 || avail.y <= 1.0 {
                avail
            } else {
                let scale = (avail.x / fw as f32).min(avail.y / fh as f32);
                Vec2::new((fw as f32 * scale).max(1.0), (fh as f32 * scale).max(1.0))
            }
        }
    };

    let render_image = |ui: &mut egui::Ui| {
        let (rect, response) = ui.allocate_exact_size(draw_size, Sense::click_and_drag());
        ui.painter().image(
            tex_id,
            rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );

        if session.can_forward_input() && (response.hovered() || response.has_focus()) {
            collect_pointer_inputs(ui, rect, inputs_out);
        }
    };

    if session.scale_mode == ViewportScaleMode::Original {
        egui::ScrollArea::both().show(ui, render_image);
    } else {
        ui.centered_and_justified(render_image);
    }

    if session.chat_open {
        render_chat_drawer(ui.ctx(), session, chat_draft, theme, actions);
    }
}

fn collect_pointer_inputs(
    ui: &egui::Ui,
    rect: egui::Rect,
    inputs_out: &mut Vec<InputEvent>,
) {
    ui.input(|i| {
        if let Some(pos) = i.pointer.hover_pos()
            && rect.contains(pos)
            && rect.width() > 0.0
            && rect.height() > 0.0
        {
            let nx = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
            let ny = ((pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
            if i.pointer.delta() != Vec2::ZERO {
                inputs_out.push(InputEvent::MouseMove { x: nx, y: ny });
            }
            for (btn, kind) in [
                (egui::PointerButton::Primary, MouseButtonKind::Left),
                (egui::PointerButton::Secondary, MouseButtonKind::Right),
                (egui::PointerButton::Middle, MouseButtonKind::Middle),
            ] {
                if i.pointer.button_pressed(btn) {
                    inputs_out.push(InputEvent::MouseButton {
                        button: kind,
                        pressed: true,
                    });
                }
                if i.pointer.button_released(btn) {
                    inputs_out.push(InputEvent::MouseButton {
                        button: kind,
                        pressed: false,
                    });
                }
            }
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

fn render_chat_drawer(
    ctx: &egui::Context,
    session: &RemoteSessionState,
    chat_draft: &mut String,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
) {
    let sid = session.id;
    egui::Area::new(egui::Id::new(("session_chat_drawer", sid.0)))
        .anchor(Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -28.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(theme.bg_panel)
                .stroke(Stroke::new(1.0_f32, theme.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(280.0);
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("会话文字聊天").strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("×").clicked() {
                                actions.push(UiAction::ToggleSessionChat(sid));
                            }
                        });
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .max_height(180.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for msg in &session.chat_messages {
                                let prefix = if msg.from_remote { "远端：" } else { "我：" };
                                ui.label(format!("{prefix}{}", msg.text));
                            }
                        });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let resp = ui.add_sized(
                            [210.0, 26.0],
                            egui::TextEdit::singleline(chat_draft).hint_text("输入消息..."),
                        );
                        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if (enter || ui.button("发送").clicked()) && !chat_draft.trim().is_empty() {
                            actions.push(UiAction::SendSessionChat(sid, chat_draft.clone()));
                            chat_draft.clear();
                        }
                    });
                });
        });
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
