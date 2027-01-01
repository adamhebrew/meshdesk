//! 远控视频 GPU 纹理视口与全量键鼠/IME 输入采集组件（严格遵循 `can_forward_input()` 门控）。

use eframe::egui::{self, Align2, Color32, CornerRadius, Margin, Sense, Stroke, Vec2};
use meshdesk_proto::InputEvent;

use crate::render::texture_presenter::VideoTexturePresenter;
use crate::state::actions::UiAction;
use crate::state::session::{RemoteSessionState, ViewportScaleMode};
use crate::state::tabs::TabId;

use super::palette::UiTheme;
use super::viewport_input::ViewportInputTracker;
pub use super::viewport_input::coalesce_input_events;

/// 渲染远控会话主视口，收集需下发到远端的 `InputEvent` 与状态动作。
#[allow(clippy::too_many_arguments)]
pub fn render_session_viewport(
    ui: &mut egui::Ui,
    session: &RemoteSessionState,
    presenter: &VideoTexturePresenter,
    input_tracker: &mut ViewportInputTracker,
    chat_draft: &mut String,
    theme: UiTheme,
    actions: &mut Vec<UiAction>,
    inputs_out: &mut Vec<InputEvent>,
) {
    let sid = session.id;

    if session.host_locked {
        input_tracker.reset_if_needed(inputs_out);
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
        input_tracker.reset_if_needed(inputs_out);
        ui.centered_and_justified(|ui| {
            theme.card_frame().show(ui, |ui| {
                ui.set_min_width(300.0);
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(&session.display_name)
                            .size(15.0)
                            .strong()
                            .color(theme.text_primary),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(&session.status_banner)
                            .size(12.5)
                            .color(theme.text_muted),
                    );
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("重新连接").color(Color32::WHITE),
                                )
                                .fill(theme.accent),
                            )
                            .clicked()
                        {
                            actions.push(UiAction::ReconnectSession(sid));
                        }
                        if ui.button("取消并返回").clicked() {
                            actions.push(UiAction::CloseTab(TabId::Remote(sid)));
                        }
                    });
                });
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

        // 点击远控画面空白处自动关闭已打开的工具栏二级弹窗
        if session.open_popover.is_some() && response.clicked() {
            actions.push(UiAction::CloseToolbarPopover(sid));
        }

        if session.can_forward_input() {
            let pointer_active = response.hovered() || response.dragged();
            input_tracker.collect(
                ui,
                rect,
                pointer_active,
                true,
                session.keymap_mode,
                inputs_out,
            );
        } else {
            input_tracker.reset_if_needed(inputs_out);
        }
    };

    if session.scale_mode == ViewportScaleMode::Original {
        egui::ScrollArea::both().show(ui, render_image);
    } else {
        ui.centered_and_justified(render_image);
    }

    // 仅观看模式悬浮提示胶囊：1 键切回操控模式，避免用户误以为鼠标失灵
    if session.view_only {
        egui::Area::new(egui::Id::new(("session_view_only_badge", sid.0)))
            .anchor(Align2::LEFT_BOTTOM, egui::vec2(14.0, -14.0))
            .order(egui::Order::Foreground)
            .show(ui.ctx(), |ui| {
                egui::Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(15, 23, 42, 228))
                    .stroke(Stroke::new(1.0_f32, theme.warn.gamma_multiply(0.75)))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("仅观看模式 · 点击切换操控")
                                        .size(11.5)
                                        .color(theme.warn),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            actions.push(UiAction::ToggleSessionViewOnly(sid));
                        }
                    });
            });
    }

    if session.chat_open {
        render_chat_drawer(ui.ctx(), session, chat_draft, theme, actions);
    }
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
                            if ui.small_button("×").on_hover_text("关闭聊天 (Esc)").clicked() {
                                actions.push(UiAction::ToggleSessionChat(sid));
                            }
                        });
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .max_height(180.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if session.chat_messages.is_empty() {
                                ui.label(
                                    egui::RichText::new("暂无消息，下方输入并按 Enter 发送")
                                        .size(11.5)
                                        .color(theme.text_muted),
                                );
                            }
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
                        let enter =
                            resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if (enter || ui.button("发送").clicked()) && !chat_draft.trim().is_empty() {
                            actions.push(UiAction::SendSessionChat(sid, chat_draft.clone()));
                            chat_draft.clear();
                        }
                    });
                });
        });
}
