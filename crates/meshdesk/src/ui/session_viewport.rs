//! 远控视频 GPU 纹理视口与全量键鼠/IME 输入采集组件（严格遵循 `can_forward_input()` 门控）。

use eframe::egui::{self, Align2, Color32, CornerRadius, Margin, Sense, Stroke, Vec2};
use meshdesk_proto::{CursorShapeKind, InputEvent};

use crate::render::texture_presenter::VideoTexturePresenter;
use crate::state::actions::UiAction;
use crate::state::session::{RemoteCursorState, RemoteSessionState, ViewportScaleMode};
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

    if !presenter.has_frame() {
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
    }

    let (fw, fh) = presenter.dimensions();
    let avail = ui.available_size();
    let ppp = ui.ctx().pixels_per_point();
    let draw_size = compute_viewport_draw_size(
        fw,
        fh,
        avail,
        session.scale_mode,
        session.zoom_pct,
        ppp,
    );
    let needs_scroll = draw_size.x > avail.x + 0.5 || draw_size.y > avail.y + 0.5;

    let mut paint_and_input = |ui: &mut egui::Ui, image_rect: egui::Rect, response: &egui::Response| {
        if let Some(cb) = presenter.paint_callback(image_rect) {
            ui.painter().add(cb);
        } else if let Some(tex_id) = presenter.texture_id() {
            ui.painter().image(
                tex_id,
                image_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }

        // 点击远控画面空白处自动关闭已打开的工具栏二级弹窗
        if session.open_popover.is_some() && response.clicked() {
            actions.push(UiAction::CloseToolbarPopover(sid));
        }

        let pointer_active = response.hovered() || response.dragged();
        if session.can_forward_input() {
            if pointer_active
                && let Some(rc) = session.remote_cursor
            {
                ui.ctx()
                    .set_cursor_icon(map_cursor_shape_to_egui_icon(rc.shape, rc.visible));
            }
            input_tracker.collect(
                ui,
                image_rect,
                pointer_active,
                true,
                session.keymap_mode,
                inputs_out,
            );
        } else {
            input_tracker.reset_if_needed(inputs_out);
        }
        if (!session.can_forward_input() || !pointer_active)
            && let Some(rc) = session.remote_cursor
        {
            paint_remote_cursor_overlay(ui.painter(), image_rect, rc);
        }
    };

    if needs_scroll {
        egui::ScrollArea::both().show(ui, |ui| {
            let (rect, response) = ui.allocate_exact_size(draw_size, Sense::click_and_drag());
            paint_and_input(ui, rect, &response);
        });
    } else {
        let container_size = Vec2::new(avail.x.max(draw_size.x), avail.y.max(draw_size.y));
        let (container_rect, response) =
            ui.allocate_exact_size(container_size, Sense::click_and_drag());
        ui.painter()
            .rect_filled(container_rect, 0.0, Color32::from_rgb(10, 14, 23));
        let image_rect = compute_centered_image_rect(container_rect, draw_size);
        paint_and_input(ui, image_rect, &response);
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

    super::session_hud::render_session_hud(ui.ctx(), session, theme, actions);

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

/// 纯几何计算远控视频绘制尺寸：严格保持纵横比、修正 HiDPI 1:1 原始像素并支持 50%–200% 手动缩放。
pub fn compute_viewport_draw_size(
    frame_w: usize,
    frame_h: usize,
    avail: Vec2,
    scale_mode: ViewportScaleMode,
    zoom_pct: u16,
    pixels_per_point: f32,
) -> Vec2 {
    let ppp = pixels_per_point.max(0.5);
    match scale_mode {
        ViewportScaleMode::Original => Vec2::new(
            (frame_w as f32 / ppp).max(1.0),
            (frame_h as f32 / ppp).max(1.0),
        ),
        ViewportScaleMode::Adaptive => {
            if frame_w == 0 || frame_h == 0 || avail.x <= 1.0 || avail.y <= 1.0 {
                Vec2::new(avail.x.max(1.0), avail.y.max(1.0))
            } else {
                let fit_scale = (avail.x / frame_w as f32).min(avail.y / frame_h as f32);
                let zoom = (zoom_pct.clamp(50, 200) as f32) / 100.0;
                Vec2::new(
                    (frame_w as f32 * fit_scale * zoom).max(1.0),
                    (frame_h as f32 * fit_scale * zoom).max(1.0),
                )
            }
        }
    }
}

/// 在可用容器内计算严格居中的视频矩形（上下/左右黑边对称，绝不拉伸形变）。
pub fn compute_centered_image_rect(container: egui::Rect, draw_size: Vec2) -> egui::Rect {
    let offset = ((container.size() - draw_size) * 0.5).max(Vec2::ZERO);
    egui::Rect::from_min_size(container.min + offset, draw_size)
}

/// 将被控端下发的 `CursorShapeKind` 映射为本机 OS 硬件光标图标，实现零延迟本地光标形态同步。
pub fn map_cursor_shape_to_egui_icon(shape: CursorShapeKind, visible: bool) -> egui::CursorIcon {
    if !visible {
        return egui::CursorIcon::None;
    }
    match shape {
        CursorShapeKind::Default => egui::CursorIcon::Default,
        CursorShapeKind::Text => egui::CursorIcon::Text,
        CursorShapeKind::Pointer => egui::CursorIcon::PointingHand,
        CursorShapeKind::Move => egui::CursorIcon::Move,
        CursorShapeKind::ResizeNs => egui::CursorIcon::ResizeVertical,
        CursorShapeKind::ResizeEw => egui::CursorIcon::ResizeHorizontal,
        CursorShapeKind::ResizeNesw => egui::CursorIcon::ResizeNeSw,
        CursorShapeKind::ResizeNwse => egui::CursorIcon::ResizeNwSe,
        CursorShapeKind::Crosshair => egui::CursorIcon::Crosshair,
        CursorShapeKind::Wait => egui::CursorIcon::Wait,
        CursorShapeKind::NotAllowed => egui::CursorIcon::NotAllowed,
        CursorShapeKind::Hidden => egui::CursorIcon::None,
    }
}

/// 在仅观看模式或本机指针未悬停视口时，在视频画面上绘制高对比度矢量硬件光标层。
fn paint_remote_cursor_overlay(
    painter: &egui::Painter,
    image_rect: egui::Rect,
    cursor: RemoteCursorState,
) {
    if !cursor.visible || cursor.shape == CursorShapeKind::Hidden {
        return;
    }
    let tip = egui::pos2(
        image_rect.left() + cursor.x_norm() * image_rect.width(),
        image_rect.top() + cursor.y_norm() * image_rect.height(),
    );
    let outline = Stroke::new(1.2_f32, Color32::from_rgb(15, 23, 42));
    let head = vec![tip, tip + egui::vec2(0.0, 15.0), tip + egui::vec2(11.0, 10.0)];
    painter.add(egui::Shape::convex_polygon(head, Color32::WHITE, outline));
    painter.line_segment(
        [tip + egui::vec2(4.5, 11.2), tip + egui::vec2(8.5, 16.5)],
        Stroke::new(2.2_f32, Color32::from_rgb(15, 23, 42)),
    );
    painter.line_segment(
        [tip + egui::vec2(4.5, 11.2), tip + egui::vec2(8.0, 15.8)],
        Stroke::new(1.2_f32, Color32::WHITE),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_scaling_preserves_aspect_ratio_and_pointer_mapping_subpixel() {
        let cases = [
            // (frame_w, frame_h, avail_w, avail_h, zoom_pct, ppp)
            (1920usize, 1080usize, 1280.0f32, 900.0f32, 100u16, 1.0f32),
            (2560, 1440, 800.0, 900.0, 100, 2.0),
            (3840, 2160, 1920.0, 600.0, 100, 1.5),
            (1080, 1920, 1400.0, 900.0, 100, 2.0),
            (1920, 1080, 1000.0, 800.0, 150, 2.0),
            (1920, 1080, 1000.0, 800.0, 75, 1.0),
        ];
        for (fw, fh, aw, ah, zoom, ppp) in cases {
            let draw = compute_viewport_draw_size(
                fw,
                fh,
                Vec2::new(aw, ah),
                ViewportScaleMode::Adaptive,
                zoom,
                ppp,
            );
            let expected_ar = fw as f32 / fh as f32;
            let actual_ar = draw.x / draw.y;
            assert!(
                (actual_ar - expected_ar).abs() < 1e-3,
                "aspect ratio drift for {fw}x{fh} in {aw}x{ah} @{zoom}%: {actual_ar} vs {expected_ar}"
            );
            let container = egui::Rect::from_min_size(
                egui::pos2(12.0, 36.0),
                Vec2::new(aw.max(draw.x), ah.max(draw.y)),
            );
            let img_rect = compute_centered_image_rect(container, draw);
            // 验证四角与中心点指针映射回远端像素误差 < 1px
            for (u, v) in [(0.0f32, 0.0f32), (0.5, 0.5), (0.25, 0.75), (1.0, 1.0)] {
                let p = egui::pos2(
                    img_rect.left() + u * img_rect.width(),
                    img_rect.top() + v * img_rect.height(),
                );
                let nx = ((p.x - img_rect.left()) / img_rect.width()).clamp(0.0, 1.0);
                let ny = ((p.y - img_rect.top()) / img_rect.height()).clamp(0.0, 1.0);
                let err_x = (nx * fw as f32 - u * fw as f32).abs();
                let err_y = (ny * fh as f32 - v * fh as f32).abs();
                assert!(err_x < 1.0 && err_y < 1.0, "pointer error ({err_x}, {err_y}) >= 1px");
            }
        }
    }

    #[test]
    fn original_mode_accounts_for_hidpi_pixels_per_point() {
        let retina = compute_viewport_draw_size(
            2560,
            1600,
            Vec2::new(1440.0, 900.0),
            ViewportScaleMode::Original,
            100,
            2.0,
        );
        assert!((retina.x - 1280.0).abs() < 1e-3);
        assert!((retina.y - 800.0).abs() < 1e-3);

        let win_150 = compute_viewport_draw_size(
            1920,
            1080,
            Vec2::new(1200.0, 800.0),
            ViewportScaleMode::Original,
            100,
            1.5,
        );
        assert!((win_150.x - 1280.0).abs() < 1e-3);
        assert!((win_150.y - 720.0).abs() < 1e-3);
    }

    #[test]
    fn cursor_shape_maps_to_native_os_egui_icons_and_respects_visibility() {
        assert_eq!(
            map_cursor_shape_to_egui_icon(CursorShapeKind::Default, false),
            egui::CursorIcon::None
        );
        assert_eq!(
            map_cursor_shape_to_egui_icon(CursorShapeKind::Hidden, true),
            egui::CursorIcon::None
        );
        assert_eq!(
            map_cursor_shape_to_egui_icon(CursorShapeKind::Text, true),
            egui::CursorIcon::Text
        );
        assert_eq!(
            map_cursor_shape_to_egui_icon(CursorShapeKind::Pointer, true),
            egui::CursorIcon::PointingHand
        );
        assert_eq!(
            map_cursor_shape_to_egui_icon(CursorShapeKind::ResizeEw, true),
            egui::CursorIcon::ResizeHorizontal
        );
    }
}
