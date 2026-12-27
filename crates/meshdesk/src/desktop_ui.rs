use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, RwLock, mpsc as std_mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use eframe::egui;
use iroh::{Endpoint, RelayUrl};
use meshdesk_transport::{
    config::{AppConfig, MAX_SAVED_DEVICES, default_data_dir},
    format_ticket,
};
use tokio::runtime::Handle;
use tracing::{info, warn};

use crate::autostart::{describe_uninstall_targets, uninstall_and_clean_all};
use crate::connect_diag::{DiagnosedError, parse_child_stderr_error};
use crate::console_state::{ConsoleState, DeviceDraft, FileRow, format_bytes};
use crate::console_tasks::{
    ConsoleTaskCoordinator, MAX_TRANSFER_HISTORY, ProbeOutcome, RemoteFilesState, RepaintHook,
};
use crate::host_service::HostRuntimeConfig;
use crate::remote_client::{IrohRemoteClient, RemoteClient};

/// 启动参数上下文（传递给原生 C/S 桌面主窗口）。
pub struct DesktopUiInit {
    pub rt_handle: Handle,
    pub endpoint: Endpoint,
    pub host_cfg: Arc<RwLock<HostRuntimeConfig>>,
    pub app_cfg: AppConfig,
    pub config_path: PathBuf,
    pub explicit_config: Option<PathBuf>,
    pub active_relay_url: Option<RelayUrl>,
    pub active_key_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavTab {
    Overview,
    Devices,
    Files,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    Network,
    Host,
    Client,
    System,
}

/// 统一双端 WCAG 2.1 AA 语义色板（17/17 达标，Linear/Tailscale 极客运维风）。
#[derive(Debug, Clone, Copy)]
struct UiPalette {
    dark: bool,
    sidebar_bg: egui::Color32,
    canvas_bg: egui::Color32,
    card_bg: egui::Color32,
    card_alt_bg: egui::Color32,
    input_bg: egui::Color32,
    nav_hover: egui::Color32,
    code_bg: egui::Color32,
    code_fg: egui::Color32,
    border: egui::Color32,
    border_subtle: egui::Color32,
    border_control: egui::Color32,
    border_focus: egui::Color32,
    text_primary: egui::Color32,
    text_muted: egui::Color32,
    accent: egui::Color32,
    accent_soft: egui::Color32,
    accent_text: egui::Color32,
    success: egui::Color32,
    success_soft: egui::Color32,
    success_text: egui::Color32,
    warning: egui::Color32,
    warning_on_fill: egui::Color32,
    warning_soft: egui::Color32,
    warning_text: egui::Color32,
    danger: egui::Color32,
    danger_soft: egui::Color32,
    danger_text: egui::Color32,
}

impl UiPalette {
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                sidebar_bg: egui::Color32::from_rgb(11, 17, 29),
                canvas_bg: egui::Color32::from_rgb(15, 22, 36),
                card_bg: egui::Color32::from_rgb(21, 30, 46),
                card_alt_bg: egui::Color32::from_rgb(28, 39, 59),
                input_bg: egui::Color32::from_rgb(13, 20, 34),
                nav_hover: egui::Color32::from_rgb(28, 39, 59),
                code_bg: egui::Color32::from_rgb(10, 15, 27),
                code_fg: egui::Color32::from_rgb(226, 232, 240),
                border: egui::Color32::from_rgb(36, 49, 71),
                border_subtle: egui::Color32::from_rgb(36, 49, 71),
                border_control: egui::Color32::from_rgb(91, 111, 142),
                border_focus: egui::Color32::from_rgb(56, 189, 248),
                text_primary: egui::Color32::from_rgb(241, 245, 249),
                text_muted: egui::Color32::from_rgb(155, 174, 198),
                accent: egui::Color32::from_rgb(37, 99, 235),
                accent_soft: egui::Color32::from_rgb(23, 42, 70),
                accent_text: egui::Color32::from_rgb(125, 211, 252),
                success: egui::Color32::from_rgb(4, 120, 87),
                success_soft: egui::Color32::from_rgb(14, 47, 40),
                success_text: egui::Color32::from_rgb(110, 231, 183),
                warning: egui::Color32::from_rgb(245, 158, 11),
                warning_on_fill: egui::Color32::from_rgb(15, 23, 42),
                warning_soft: egui::Color32::from_rgb(54, 37, 13),
                warning_text: egui::Color32::from_rgb(252, 211, 77),
                danger: egui::Color32::from_rgb(220, 38, 38),
                danger_soft: egui::Color32::from_rgb(59, 24, 32),
                danger_text: egui::Color32::from_rgb(252, 165, 165),
            }
        } else {
            Self {
                dark: false,
                sidebar_bg: egui::Color32::from_rgb(248, 250, 252),
                canvas_bg: egui::Color32::from_rgb(241, 245, 249),
                card_bg: egui::Color32::WHITE,
                card_alt_bg: egui::Color32::from_rgb(248, 250, 252),
                input_bg: egui::Color32::from_rgb(248, 250, 252),
                nav_hover: egui::Color32::from_rgb(236, 241, 248),
                code_bg: egui::Color32::from_rgb(15, 23, 42),
                code_fg: egui::Color32::from_rgb(226, 232, 240),
                border: egui::Color32::from_rgb(226, 232, 240),
                border_subtle: egui::Color32::from_rgb(226, 232, 240),
                border_control: egui::Color32::from_rgb(125, 140, 163),
                border_focus: egui::Color32::from_rgb(29, 78, 216),
                text_primary: egui::Color32::from_rgb(15, 23, 42),
                text_muted: egui::Color32::from_rgb(71, 85, 105),
                accent: egui::Color32::from_rgb(29, 78, 216),
                accent_soft: egui::Color32::from_rgb(239, 246, 255),
                accent_text: egui::Color32::from_rgb(29, 78, 216),
                success: egui::Color32::from_rgb(4, 120, 87),
                success_soft: egui::Color32::from_rgb(236, 253, 245),
                success_text: egui::Color32::from_rgb(4, 120, 87),
                warning: egui::Color32::from_rgb(180, 83, 9),
                warning_on_fill: egui::Color32::WHITE,
                warning_soft: egui::Color32::from_rgb(255, 251, 235),
                warning_text: egui::Color32::from_rgb(146, 64, 14),
                danger: egui::Color32::from_rgb(185, 28, 28),
                danger_soft: egui::Color32::from_rgb(254, 242, 242),
                danger_text: egui::Color32::from_rgb(185, 28, 28),
            }
        }
    }
}

fn repaint_hook(ctx: &egui::Context) -> RepaintHook {
    let repaint = ctx.clone();
    Arc::new(move || repaint.request_repaint())
}

/// 在主线程启动纯原生 C/S 桌面控制端/被控端统一界面（无浏览器、无本地 HTTP 服务）。
pub fn run_desktop_console(init: DesktopUiInit) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1140.0, 760.0])
            .with_min_inner_size([900.0, 600.0])
            .with_icon(Arc::new(build_window_icon()))
            .with_title("MeshDesk · 跨平台远程桌面与虚拟组网"),
        ..Default::default()
    };

    eframe::run_native(
        "MeshDesk",
        options,
        Box::new(move |cc| {
            configure_cjk_fonts(&cc.egui_ctx);
            configure_theme(&cc.egui_ctx, true);
            Ok(Box::new(MeshDeskApp::new(init)))
        }),
    )
    .map_err(|err| anyhow::anyhow!("启动原生桌面界面失败: {err}"))
}

/// 纯 Rust 生成 64×64 抗锯齿 MeshDesk 几何“M”窗口与任务栏图标，替代默认黑色 e 图标。
fn build_window_icon() -> egui::IconData {
    const SIZE: usize = 64;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];

    let seg_dist = |px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32| -> f32 {
        let vx = bx - ax;
        let vy = by - ay;
        let wx = px - ax;
        let wy = py - ay;
        let c1 = vx * wx + vy * wy;
        if c1 <= 0.0 {
            return ((px - ax).powi(2) + (py - ay).powi(2)).sqrt();
        }
        let c2 = vx * vx + vy * vy;
        if c2 <= c1 {
            return ((px - bx).powi(2) + (py - by).powi(2)).sqrt();
        }
        let t = c1 / c2;
        let cx = ax + t * vx;
        let cy = ay + t * vy;
        ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
    };

    let radius = 15.0f32;
    let half = 28.0f32;
    let center = (SIZE as f32 - 1.0) * 0.5;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let px = x as f32;
            let py = y as f32;
            let dx = (px - center).abs() - (half - radius);
            let dy = (py - center).abs() - (half - radius);
            let sdf = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt()
                + dx.max(dy).min(0.0)
                - radius;

            let bg_alpha = (0.5 - sdf).clamp(0.0, 1.0);
            if bg_alpha <= 0.0 {
                continue;
            }

            // Subtle vertical/diagonal blue gradient (#3B82F6 -> #1D4ED8)
            let grad = ((px + py) / (2.0 * SIZE as f32)).clamp(0.0, 1.0);
            let mut r = 59.0 * (1.0 - grad) + 29.0 * grad;
            let mut g = 130.0 * (1.0 - grad) + 78.0 * grad;
            let mut b = 246.0 * (1.0 - grad) + 216.0 * grad;

            // Geometric M strokes
            let d_m = seg_dist(px, py, 18.0, 46.0, 18.0, 19.0)
                .min(seg_dist(px, py, 18.0, 19.0, 32.0, 35.0))
                .min(seg_dist(px, py, 32.0, 35.0, 46.0, 19.0))
                .min(seg_dist(px, py, 46.0, 19.0, 46.0, 46.0));
            let m_alpha = (3.4 - d_m).clamp(0.0, 1.0);
            r = r * (1.0 - m_alpha) + 255.0 * m_alpha;
            g = g * (1.0 - m_alpha) + 255.0 * m_alpha;
            b = b * (1.0 - m_alpha) + 255.0 * m_alpha;

            // Emerald mesh node accents (#6EE7B7)
            let d_node = ((px - 18.0).powi(2) + (py - 19.0).powi(2))
                .sqrt()
                .min(((px - 46.0).powi(2) + (py - 19.0).powi(2)).sqrt())
                .min(((px - 32.0).powi(2) + (py - 35.0).powi(2)).sqrt());
            let node_alpha = (4.0 - d_node).clamp(0.0, 1.0);
            r = r * (1.0 - node_alpha) + 110.0 * node_alpha;
            g = g * (1.0 - node_alpha) + 231.0 * node_alpha;
            b = b * (1.0 - node_alpha) + 183.0 * node_alpha;

            let idx = (y * SIZE + x) * 4;
            rgba[idx] = r.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 3] = (bg_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    egui::IconData {
        rgba,
        width: SIZE as u32,
        height: SIZE as u32,
    }
}

fn configure_cjk_fonts(ctx: &egui::Context) {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") {
        for p in [
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
            "/System/Library/Fonts/STHeiti Light.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/System/Library/Fonts/Supplemental/Songti.ttc",
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
            "/Library/Fonts/Arial Unicode.ttf",
        ] {
            candidates.push(PathBuf::from(p));
        }
    } else if cfg!(target_os = "windows") {
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let fonts_dir = PathBuf::from(sys_root).join("Fonts");
        for name in ["msyh.ttc", "msyh.ttf", "Deng.ttf", "simhei.ttf", "simsun.ttc"] {
            candidates.push(fonts_dir.join(name));
        }
    } else {
        for p in [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        ] {
            candidates.push(PathBuf::from(p));
        }
    }

    for path in &candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("os_cjk".to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "os_cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("os_cjk".to_owned());
            ctx.set_fonts(fonts);
            info!(font = %path.display(), "loaded system CJK font for native desktop UI");
            return;
        }
    }
    warn!("no system CJK font found; falling back to default egui fonts");
}

fn build_visuals(dark: bool) -> egui::Visuals {
    let p = UiPalette::for_mode(dark);
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };

    visuals.panel_fill = p.canvas_bg;
    visuals.window_fill = p.card_bg;
    visuals.extreme_bg_color = p.input_bg;
    visuals.code_bg_color = p.code_bg;
    visuals.selection.bg_fill = p.accent;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
    visuals.window_corner_radius = egui::CornerRadius::same(10);
    visuals.window_stroke = egui::Stroke::new(1.0_f32, p.border_subtle);
    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
    visuals.slider_trailing_fill = true;

    let r_btn = egui::CornerRadius::same(6);
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);
    visuals.widgets.noninteractive.bg_fill = p.card_bg;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, p.border_subtle);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, p.text_primary);

    visuals.widgets.inactive.corner_radius = r_btn;
    visuals.widgets.inactive.bg_fill = p.card_alt_bg;
    visuals.widgets.inactive.weak_bg_fill = p.card_alt_bg;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, p.border_control);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, p.text_primary);

    visuals.widgets.hovered.corner_radius = r_btn;
    visuals.widgets.hovered.bg_fill = if dark {
        egui::Color32::from_rgb(38, 52, 76)
    } else {
        egui::Color32::from_rgb(236, 242, 249)
    };
    visuals.widgets.hovered.weak_bg_fill = visuals.widgets.hovered.bg_fill;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, p.border_focus);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, p.text_primary);

    visuals.widgets.active.corner_radius = r_btn;
    visuals.widgets.active.bg_fill = p.accent;
    visuals.widgets.active.weak_bg_fill = p.accent;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.5_f32, p.border_focus);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.5_f32, egui::Color32::WHITE);

    visuals.widgets.open.corner_radius = r_btn;
    visuals.widgets.open.bg_fill = visuals.widgets.hovered.bg_fill;
    visuals.widgets.open.weak_bg_fill = visuals.widgets.hovered.bg_fill;
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0_f32, p.border_focus);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0_f32, p.text_primary);
    visuals
}

fn configure_theme(ctx: &egui::Context, dark: bool) {
    // 同时写入深色与浅色两套主题，并显式锁定默认深色 ThemePreference。
    ctx.set_visuals_of(egui::Theme::Dark, build_visuals(true));
    ctx.set_visuals_of(egui::Theme::Light, build_visuals(false));
    ctx.set_theme(if dark {
        egui::ThemePreference::Dark
    } else {
        egui::ThemePreference::Light
    });
    ctx.style_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size.y = 28.0;
        style.spacing.window_margin = egui::Margin::same(14);
    });
}

fn card_frame(ui: &egui::Ui, p: UiPalette) -> egui::Frame {
    let shadow = if p.dark {
        egui::Shadow::NONE
    } else {
        egui::Shadow {
            offset: [0, 2],
            blur: 8,
            spread: 0,
            color: egui::Color32::from_black_alpha(10),
        }
    };
    egui::Frame::group(ui.style())
        .fill(p.card_bg)
        .stroke(egui::Stroke::new(1.0_f32, p.border_subtle))
        .corner_radius(egui::CornerRadius::same(10))
        .shadow(shadow)
        .outer_margin(egui::Margin {
            left: 0,
            right: 4,
            top: 0,
            bottom: 0,
        })
        .inner_margin(egui::Margin::same(14))
}

fn subtle_card_frame(ui: &egui::Ui, p: UiPalette) -> egui::Frame {
    egui::Frame::group(ui.style())
        .fill(p.card_alt_bg)
        .stroke(egui::Stroke::new(1.0_f32, p.border_subtle))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(12, 10))
}

fn pill_badge(ui: &mut egui::Ui, text: &str, bg: egui::Color32, fg: egui::Color32) {
    egui::Frame::group(ui.style())
        .fill(bg)
        .stroke(egui::Stroke::NONE)
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).color(fg).strong().size(11.5));
        });
}

/// 现代左对齐侧边栏导航项：选中时左侧带精致高亮指示条，支持可选未保存圆点提示。
fn nav_item_button(
    ui: &mut egui::Ui,
    p: UiPalette,
    selected: bool,
    icon: &str,
    label: &str,
    show_dot: bool,
) -> egui::Response {
    let desired = egui::vec2(ui.available_width(), 36.0);
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click());

    if ui.is_rect_visible(rect) {
        let bg = if selected {
            p.accent_soft
        } else if response.hovered() {
            p.nav_hover
        } else {
            egui::Color32::TRANSPARENT
        };
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::same(7), bg);

        if selected {
            let bar = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 3.0, rect.top() + 7.0),
                egui::pos2(rect.left() + 6.0, rect.bottom() - 7.0),
            );
            painter.rect_filled(bar, egui::CornerRadius::same(2), p.accent_text);
        }

        let icon_color = if selected { p.accent_text } else { p.text_muted };
        let text_color = if selected { p.accent_text } else { p.text_primary };

        painter.text(
            egui::pos2(rect.left() + 16.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            icon,
            egui::FontId::proportional(14.0),
            icon_color,
        );
        painter.text(
            egui::pos2(rect.left() + 38.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(13.5),
            text_color,
        );
        if show_dot {
            painter.circle_filled(
                egui::pos2(rect.right() - 12.0, rect.center().y),
                3.5,
                p.warning,
            );
        }
    }
    response
}

fn clickable_health_pill(
    ui: &mut egui::Ui,
    text: &str,
    bg: egui::Color32,
    fg: egui::Color32,
) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(text).color(fg).strong().size(12.0))
            .fill(bg)
            .stroke(egui::Stroke::NONE)
            .corner_radius(egui::CornerRadius::same(12)),
    )
}

fn draw_brand_emblem(ui: &mut egui::Ui, p: UiPalette) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(38.0, 38.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, egui::CornerRadius::same(10), p.accent);

    let l = rect.left() + 9.5;
    let r = rect.right() - 9.5;
    let t = rect.top() + 10.0;
    let b = rect.bottom() - 10.0;
    let cx = rect.center().x;
    let mid_y = rect.center().y + 1.5;

    let stroke = egui::Stroke::new(2.6_f32, egui::Color32::WHITE);
    let p_bl = egui::pos2(l, b);
    let p_tl = egui::pos2(l, t);
    let p_mid = egui::pos2(cx, mid_y);
    let p_tr = egui::pos2(r, t);
    let p_br = egui::pos2(r, b);

    painter.line_segment([p_bl, p_tl], stroke);
    painter.line_segment([p_tl, p_mid], stroke);
    painter.line_segment([p_mid, p_tr], stroke);
    painter.line_segment([p_tr, p_br], stroke);

    // Mesh node accents
    let dot = egui::Color32::from_rgb(110, 231, 183);
    painter.circle_filled(p_tl, 2.4, dot);
    painter.circle_filled(p_tr, 2.4, dot);
    painter.circle_filled(p_mid, 2.6, dot);
}

struct MeshDeskApp {
    state: ConsoleState,
    tasks: ConsoleTaskCoordinator,
    explicit_config: Option<PathBuf>,
    endpoint_id: String,
    ticket: String,

    // Pure UI ephemeral state
    tab: NavTab,
    settings_section: SettingsSection,
    dark_mode: bool,
    restart_required: bool,
    focus_quick_target: bool,
    show_ticket: bool,
    notice: Option<(String, bool, Instant)>,
    device_search: String,
    device_group_filter: String,
    editing_device_idx: Option<usize>,
    dev_form_name: String,
    dev_form_peer_id: String,
    dev_form_group: String,
    dev_form_note: String,
    dev_form_pinned: bool,
    remote_file_filter: String,
    custom_upload_path: String,
    show_access_token: bool,
    show_host_token: bool,
    new_allow_peer: String,
    show_client_token: bool,
    confirm_uninstall_all: bool,
    uninstall_busy: bool,
    toml_preview: String,
    session_err_tx: std_mpsc::Sender<(String, DiagnosedError)>,
    session_err_rx: std_mpsc::Receiver<(String, DiagnosedError)>,
    last_session_error: Option<(String, DiagnosedError)>,
}

impl MeshDeskApp {
    fn new(init: DesktopUiInit) -> Self {
        let endpoint_id = init.endpoint.id().to_string();
        let ticket = format_ticket(&init.endpoint).to_string();

        let toml_preview = truncate_utf8(
            std::fs::read_to_string(&init.config_path)
                .unwrap_or_else(|_| toml::to_string_pretty(&init.app_cfg).unwrap_or_default()),
            65536,
        );

        let remote_client: Arc<dyn RemoteClient> = Arc::new(IrohRemoteClient::new(init.endpoint));
        let mut state = ConsoleState::new(
            init.app_cfg,
            init.host_cfg,
            init.config_path,
            init.active_relay_url,
            init.active_key_path,
        );
        state.refresh_local_storage_stats();

        let tasks = ConsoleTaskCoordinator::new(init.rt_handle, remote_client);
        tasks.refresh_monitors_async(None);
        tasks.refresh_autostart_async(None);
        let (session_err_tx, session_err_rx) = std_mpsc::channel();

        Self {
            state,
            tasks,
            explicit_config: init.explicit_config,
            endpoint_id,
            ticket,
            tab: NavTab::Overview,
            settings_section: SettingsSection::Network,
            dark_mode: true,
            restart_required: false,
            focus_quick_target: false,
            show_ticket: false,
            notice: None,
            device_search: String::new(),
            device_group_filter: "全部".to_string(),
            editing_device_idx: None,
            dev_form_name: String::new(),
            dev_form_peer_id: String::new(),
            dev_form_group: "默认".to_string(),
            dev_form_note: String::new(),
            dev_form_pinned: false,
            remote_file_filter: String::new(),
            custom_upload_path: String::new(),
            show_access_token: false,
            show_host_token: false,
            new_allow_peer: String::new(),
            show_client_token: false,
            confirm_uninstall_all: false,
            uninstall_busy: false,
            toml_preview,
            session_err_tx,
            session_err_rx,
            last_session_error: None,
        }
    }

    fn set_notice(&mut self, msg: impl Into<String>, is_err: bool) {
        self.notice = Some((msg.into(), is_err, Instant::now()));
    }

    fn open_settings(&mut self, section: SettingsSection) {
        self.tab = NavTab::Settings;
        self.settings_section = section;
        if section == SettingsSection::System {
            self.state.refresh_local_storage_stats();
        }
    }

    fn save_config(&mut self) {
        match self.state.save() {
            Ok(outcome) => {
                self.toml_preview = truncate_utf8(outcome.rendered_toml, 65536);
                if outcome.restart_required {
                    self.restart_required = true;
                }
                self.set_notice(outcome.message, false);
            }
            Err(err) => self.set_notice(err.to_string(), true),
        }
    }

    fn run_manual_cleanup(&mut self) {
        let outcome = self.state.run_manual_cleanup();
        self.set_notice(outcome.message, false);
    }

    fn save_device_form(&mut self) {
        let draft = DeviceDraft {
            name: self.dev_form_name.clone(),
            peer_id: self.dev_form_peer_id.clone(),
            group: self.dev_form_group.clone(),
            note: self.dev_form_note.clone(),
            pinned: self.dev_form_pinned,
        };
        match self.state.upsert_device(self.editing_device_idx, draft) {
            Ok((name, outcome)) => {
                self.editing_device_idx = None;
                self.dev_form_name.clear();
                self.dev_form_peer_id.clear();
                self.dev_form_note.clear();
                self.dev_form_pinned = false;
                self.toml_preview = truncate_utf8(outcome.rendered_toml, 65536);
                self.set_notice(format!("已保存设备「{name}」到设备簿"), false);
            }
            Err(err) => self.set_notice(err.to_string(), true),
        }
    }

    fn trigger_uninstall_and_clean_all(&mut self) {
        if self.uninstall_busy {
            return;
        }
        self.uninstall_busy = true;
        match uninstall_and_clean_all(Some(self.state.config_path())) {
            Ok(summary) => {
                self.set_notice(format!("{summary}，程序即将自动退出..."), false);
                std::thread::spawn(|| {
                    std::thread::sleep(Duration::from_millis(250));
                    std::process::exit(0);
                });
            }
            Err(err) => {
                self.uninstall_busy = false;
                self.set_notice(format!("彻底卸载清理失败：{err}"), true);
            }
        }
    }

    fn launch_remote_desktop(
        &mut self,
        ctx: &egui::Context,
        override_target: Option<&str>,
        force_view_only: bool,
    ) {
        self.last_session_error = None;
        let (target, spec) = match self
            .state
            .build_session_spec(override_target, force_view_only)
        {
            Ok(pair) => pair,
            Err(err) => {
                self.set_notice(format!("{err}"), true);
                return;
            }
        };

        match spec.spawn_child_window() {
            Ok(mut child) => {
                let pid = child.id();
                info!(pid, %target, "launched native remote desktop window via session spec");
                if let Some(rendered) = self.state.touch_device_connected(&target) {
                    self.toml_preview = truncate_utf8(rendered, 65536);
                }
                let err_tx = self.session_err_tx.clone();
                let repaint = repaint_hook(ctx);
                let watch_target = target.clone();
                let _ = std::thread::Builder::new()
                    .name("meshdesk-session-watch".to_string())
                    .spawn(move || {
                        let mut stderr_buf = String::new();
                        if let Some(mut stderr) = child.stderr.take() {
                            let _ = stderr.read_to_string(&mut stderr_buf);
                        }
                        let exit_code = child.wait().ok().and_then(|s| s.code());
                        if let Some(diag) = parse_child_stderr_error(&stderr_buf, exit_code) {
                            let _ = err_tx.send((watch_target, diag));
                            repaint();
                        }
                    });
                let mode_tag = if spec.view_only {
                    "仅观看"
                } else {
                    "操控模式"
                };
                self.set_notice(
                    format!("已拉起远控桌面窗口（{mode_tag}，进程号：{pid}）"),
                    false,
                );
            }
            Err(err) => {
                self.set_notice(format!("启动远控窗口失败：{err}"), true);
            }
        }
    }

    fn trigger_ping_probe(&mut self, ctx: &egui::Context, override_target: Option<&str>) {
        match self
            .state
            .resolve_peer_target(override_target, Some(Duration::from_secs(12)))
        {
            Ok(target) => self.tasks.start_ping_probe(target, repaint_hook(ctx)),
            Err(err) => self.set_notice(err.to_string(), true),
        }
    }

    fn trigger_list_files(&mut self, ctx: &egui::Context, override_target: Option<&str>) {
        match self
            .state
            .resolve_peer_target(override_target, Some(Duration::from_secs(12)))
        {
            Ok(target) => {
                self.remote_file_filter.clear();
                self.tasks.start_list_files(target, repaint_hook(ctx));
            }
            Err(err) => self.set_notice(err.to_string(), true),
        }
    }

    fn trigger_pull_file(&mut self, ctx: &egui::Context, remote_name: String) {
        let target = match self.state.resolve_peer_target(None, None) {
            Ok(t) => t,
            Err(err) => {
                self.set_notice(err.to_string(), true);
                return;
            }
        };
        let dest_dir = self.state.resolved_transfer_dir();
        if let Err(err) = self
            .tasks
            .start_pull_file(target, remote_name, dest_dir, repaint_hook(ctx))
        {
            self.set_notice(err.to_string(), true);
        }
    }

    fn trigger_push_file(&mut self, ctx: &egui::Context, local_path: PathBuf) {
        let target = match self.state.resolve_peer_target(None, None) {
            Ok(t) => t,
            Err(err) => {
                self.set_notice(err.to_string(), true);
                return;
            }
        };
        if let Err(err) = self
            .tasks
            .start_push_file(target, local_path, repaint_hook(ctx))
        {
            self.set_notice(err.to_string(), true);
        }
    }

    fn drain_async_events(&mut self) {
        let report = self.tasks.drain();
        if report.transfer_finished {
            self.state.refresh_local_storage_stats();
        }
        for (msg, is_err) in report.notices {
            self.set_notice(msg, is_err);
        }
        while let Ok((target, diag)) = self.session_err_rx.try_recv() {
            self.set_notice(diag.format_for_banner(), true);
            self.last_session_error = Some((target, diag));
        }
    }

    fn apply_preset(&mut self, mw: u16, fps: u8, br: u32, view_only: bool, label: &str) {
        self.state.apply_preset(mw, fps, br, view_only);
        self.set_notice(format!("已切换至「{label}」画质档位"), false);
    }

    fn render_sidebar(&mut self, ctx: &egui::Context, p: UiPalette) {
        egui::SidePanel::left("meshdesk_sidebar")
            .resizable(false)
            .exact_width(218.0)
            .frame(
                egui::Frame::group(ctx.style().as_ref())
                    .fill(p.sidebar_bg)
                    .stroke(egui::Stroke::new(1.0_f32, p.border_subtle))
                    .inner_margin(egui::Margin::symmetric(12, 14)),
            )
            .show(ctx, |ui| {
                // Brand header with geometric M logo
                ui.horizontal(|ui| {
                    draw_brand_emblem(ui, p);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("MeshDesk")
                                    .strong()
                                    .size(18.0)
                                    .color(p.text_primary),
                            );
                            pill_badge(
                                ui,
                                concat!("v", env!("CARGO_PKG_VERSION")),
                                p.accent_soft,
                                p.accent_text,
                            );
                        });
                        ui.label(
                            egui::RichText::new("原生远程桌面 · 虚拟组网")
                                .color(p.text_muted)
                                .size(11.0),
                        );
                    });
                });

                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new("高频工作区")
                        .color(p.text_muted)
                        .size(11.0)
                        .strong(),
                );
                ui.add_space(4.0);

                let nav_items = [
                    (NavTab::Overview, "◈", "总览与直连", false),
                    (NavTab::Devices, "❖", "设备簿", false),
                    (NavTab::Files, "⇄", "文件传输", false),
                    (NavTab::Settings, "⚙", "设置中心", self.state.dirty()),
                ];

                for (tab, icon, label, dot) in nav_items {
                    let selected = self.tab == tab;
                    if nav_item_button(ui, p, selected, icon, label, dot).clicked() {
                        self.tab = tab;
                        if tab == NavTab::Files
                            || (tab == NavTab::Settings
                                && self.settings_section == SettingsSection::System)
                        {
                            self.state.refresh_local_storage_stats();
                        }
                    }
                    ui.add_space(3.0);
                }

                // Bottom online status card
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(2.0);
                    subtle_card_frame(ui, p).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                            ui.horizontal(|ui| {
                                pill_badge(ui, "● 被控在线", p.success_soft, p.success_text);
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("复制 ID").clicked() {
                                            ctx.copy_text(self.endpoint_id.clone());
                                            self.set_notice("已复制本机节点 ID", false);
                                        }
                                    },
                                );
                            });
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(short_id(&self.endpoint_id))
                                    .monospace()
                                    .size(11.5)
                                    .color(p.text_primary),
                            );
                            let os_name = match std::env::consts::OS {
                                "macos" => "macOS",
                                "windows" => "Windows",
                                "linux" => "Linux",
                                other => other,
                            };
                            ui.label(
                                egui::RichText::new(format!(
                                    "{os_name} · {} · {} 台已存设备",
                                    std::env::consts::ARCH,
                                    self.state.devices().len()
                                ))
                                .color(p.text_muted)
                                .size(11.0),
                            );
                        });
                    });
                });
            });
    }

    fn render_topbar(&mut self, ctx: &egui::Context, p: UiPalette) {
        egui::TopBottomPanel::top("meshdesk_topbar")
            .frame(
                egui::Frame::group(ctx.style().as_ref())
                    .fill(p.card_bg)
                    .stroke(egui::Stroke::new(1.0_f32, p.border_subtle))
                    .inner_margin(egui::Margin::symmetric(18, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (title, sub) = match self.tab {
                        NavTab::Overview => (
                            "总览与快捷直连",
                            "查看健康态、一键直连常用设备或探测 NAT 打洞质量（Cmd/Ctrl+K 快速聚焦）",
                        ),
                        NavTab::Devices => (
                            "设备簿与组网",
                            "管理常用远端设备分组、置顶收藏，支持一键远控、测速与传文件",
                        ),
                        NavTab::Files => (
                            "文件传输中心",
                            "独立 QUIC 通道双向上传/下载（支持断点续传、目录上传与端到端 CRC32 校验）",
                        ),
                        NavTab::Settings => match self.settings_section {
                            SettingsSection::Network => (
                                "设置中心 · 网络与安全",
                                "配置自建 Linux 中继、节点私钥与全局会话访问口令",
                            ),
                            SettingsSection::Host => (
                                "设置中心 · 本机被控服务",
                                "管理共享屏幕、键鼠/音频/文件权限、磁盘配额与访问白名单",
                            ),
                            SettingsSection::Client => (
                                "设置中心 · 主控画面偏好",
                                "配置画质预设、编码宽度、目标帧率、码率上限与截图配额",
                            ),
                            SettingsSection::System => (
                                "设置中心 · 系统与开机自启",
                                "管理静默后台自启、监控磁盘配额并一键清理临时缓存",
                            ),
                        },
                    };

                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(title)
                                .strong()
                                .size(16.5)
                                .color(p.text_primary),
                        );
                        ui.label(egui::RichText::new(sub).color(p.text_muted).size(12.0));
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let save_label = if self.state.dirty() {
                            "保存配置 •"
                        } else {
                            "保存配置"
                        };
                        if ui
                            .add_sized(
                                [92.0, 30.0],
                                egui::Button::new(
                                    egui::RichText::new(save_label)
                                        .color(egui::Color32::WHITE)
                                        .strong()
                                        .size(12.5),
                                )
                                .fill(p.accent)
                                .stroke(egui::Stroke::NONE)
                                .corner_radius(egui::CornerRadius::same(6)),
                            )
                            .clicked()
                        {
                            self.save_config();
                        }

                        if self.state.dirty()
                            && ui
                                .add_sized([76.0, 30.0], egui::Button::new("放弃修改"))
                                .clicked()
                        {
                            self.state.discard_changes();
                            self.set_notice("已恢复为上次保存的配置", false);
                        }

                        if ui
                            .add_sized(
                                [88.0, 30.0],
                                egui::Button::new(
                                    egui::RichText::new(if self.dark_mode {
                                        "☀ 浅色"
                                    } else {
                                        "☾ 深色"
                                    })
                                    .size(12.5),
                                ),
                            )
                            .clicked()
                        {
                            self.dark_mode = !self.dark_mode;
                            configure_theme(ctx, self.dark_mode);
                        }
                    });
                });
            });
    }

    fn render_notice_bar(&mut self, ctx: &egui::Context, p: UiPalette) {
        let should_clear = self
            .notice
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() > Duration::from_secs(6));
        if should_clear {
            self.notice = None;
        }
        if let Some((msg, is_err, _)) = self.notice.clone() {
            let (bg, fg, icon) = if is_err {
                (p.danger_soft, p.danger_text, "▲")
            } else {
                (p.success_soft, p.success_text, "✓")
            };
            egui::TopBottomPanel::bottom("meshdesk_notice_bar")
                .frame(
                    egui::Frame::group(ctx.style().as_ref())
                        .fill(bg)
                        .stroke(egui::Stroke::new(1.0_f32, fg))
                        .inner_margin(egui::Margin::symmetric(16, 7)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(icon).color(fg).strong());
                        ui.label(egui::RichText::new(msg).color(p.text_primary).size(12.5));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("关闭").clicked() {
                                self.notice = None;
                            }
                        });
                    });
                });
        }
    }

    fn render_overview(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: UiPalette) {
        // Compact single-row wrapping Health Strip (replaces cramped 4-col KPI grid at 900x600)
        let sec_score = self.state.security_posture().score;
        let (relay_label, relay_bg, relay_fg) = if self.state.active_relay_url().is_some() {
            ("● 私有中继已启用", p.success_soft, p.success_text)
        } else {
            ("● 公网默认中继 (点击配置)", p.warning_soft, p.warning_text)
        };
        let mon_text = if self.tasks.monitors().is_empty() {
            "本机被控: 默认主屏".to_string()
        } else {
            let m = self
                .tasks
                .monitors()
                .iter()
                .find(|m| m.is_primary)
                .unwrap_or(&self.tasks.monitors()[0]);
            format!("本机被控: {}屏 {}×{}", self.tasks.monitors().len(), m.width, m.height)
        };
        let (sec_bg, sec_fg) = if sec_score == 3 {
            (p.success_soft, p.success_text)
        } else {
            (p.warning_soft, p.warning_text)
        };
        let (auto_text, auto_bg, auto_fg) = if self.tasks.autostart().running {
            ("后台自启: 运行中", p.success_soft, p.success_text)
        } else if self.tasks.autostart().installed {
            ("后台自启: 已安装", p.warning_soft, p.warning_text)
        } else {
            ("后台自启: 未开启", p.accent_soft, p.accent_text)
        };

        card_frame(ui, p)
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    if clickable_health_pill(ui, relay_label, relay_bg, relay_fg).clicked() {
                        self.open_settings(SettingsSection::Network);
                    }
                    if clickable_health_pill(ui, &mon_text, p.accent_soft, p.accent_text).clicked() {
                        self.open_settings(SettingsSection::Host);
                    }
                    if clickable_health_pill(
                        ui,
                        &format!("安全评分: {sec_score}/3"),
                        sec_bg,
                        sec_fg,
                    )
                    .clicked()
                    {
                        self.open_settings(SettingsSection::Network);
                    }
                    if clickable_health_pill(ui, auto_text, auto_bg, auto_fg).clicked() {
                        self.open_settings(SettingsSection::System);
                    }
                });
            });

        ui.add_space(10.0);

        // Quick Connect Hero Card
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("快速远程连接").strong().size(15.5));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    pill_badge(
                        ui,
                        &format!(
                            "{}px · {}帧 · {}kbps",
                            if self.state.draft.client_max_width == 0 {
                                "原生".to_string()
                            } else {
                                self.state.draft.client_max_width.to_string()
                            },
                            self.state.draft.client_fps,
                            self.state.draft.client_bitrate_kbps
                        ),
                        p.accent_soft,
                        p.accent_text,
                    );
                });
            });
            ui.label(
                egui::RichText::new("粘贴远端节点 ID 或完整连接凭证，按回车或点击按钮立即建立低延迟远控连接")
                    .color(p.text_muted)
                    .size(12.0),
            );
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                let edit = ui.add_sized(
                    [(ui.available_width() - 224.0).max(180.0), 34.0],
                    egui::TextEdit::singleline(&mut self.state.draft.quick_target)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("输入远端节点 ID 或连接凭证..."),
                );
                if self.focus_quick_target {
                    edit.request_focus();
                    self.focus_quick_target = false;
                }
                let enter_pressed =
                    edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                let connect_clicked = ui
                    .add_sized(
                        [122.0, 34.0],
                        egui::Button::new(
                            egui::RichText::new("连接远端桌面")
                                .color(egui::Color32::WHITE)
                                .strong(),
                        )
                        .fill(p.success)
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(egui::CornerRadius::same(6)),
                    )
                    .clicked();

                let view_clicked = ui
                    .add_sized(
                        [86.0, 34.0],
                        egui::Button::new(egui::RichText::new("仅观看").strong())
                            .corner_radius(egui::CornerRadius::same(6)),
                    )
                    .clicked();

                if enter_pressed || connect_clicked {
                    self.launch_remote_desktop(ctx, None, false);
                } else if view_clicked {
                    self.launch_remote_desktop(ctx, None, true);
                }
            });

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("画质档位：").color(p.text_muted).size(12.0));
                if ui.small_button("流畅 720p · 30帧").clicked() {
                    self.apply_preset(1280, 30, 4000, false, "流畅 720p");
                }
                if ui.small_button("高清 1080p · 30帧").clicked() {
                    self.apply_preset(1920, 30, 8000, false, "高清 1080p");
                }
                if ui.small_button("超清 2K · 60帧").clicked() {
                    self.apply_preset(2560, 60, 16000, false, "超清 2K");
                }
                ui.separator();
                if ui.small_button("探测 NAT 与延迟").clicked() {
                    self.trigger_ping_probe(ctx, None);
                }
                if ui.small_button("打开文件传输").clicked() {
                    self.tab = NavTab::Files;
                    self.state.refresh_local_storage_stats();
                    self.trigger_list_files(ctx, None);
                }
                if ui.small_button("★ 收藏到设备簿").clicked() {
                    let target = self.state.active_target_str();
                    if target.is_empty() {
                        self.set_notice("请先输入远端节点 ID 再收藏", true);
                    } else {
                        self.dev_form_peer_id = target;
                        if self.dev_form_name.trim().is_empty() {
                            self.dev_form_name = format!("远端设备 {}", self.state.devices().len() + 1);
                        }
                        self.editing_device_idx = None;
                        self.tab = NavTab::Devices;
                        self.set_notice("已带入节点 ID，请填写别名后点击保存设备", false);
                    }
                }
            });

            // Inline NAT Probe Result
            match self.tasks.probe().clone() {
                ProbeOutcome::Idle => {}
                ProbeOutcome::Loading(msg) => {
                    ui.add_space(8.0);
                    subtle_card_frame(ui, p).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(msg);
                        });
                    });
                }
                ProbeOutcome::Err(err) => {
                    ui.add_space(8.0);
                    subtle_card_frame(ui, p).show(ui, |ui| {
                        ui.colored_label(p.danger_text, err);
                    });
                }
                ProbeOutcome::PingOk {
                    path_kind,
                    path_detail,
                    rtt_ms,
                    host_note,
                } => {
                    ui.add_space(8.0);
                    subtle_card_frame(ui, p).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            let (bg, fg, label) = if path_kind == "DIRECT" {
                                (p.success_soft, p.success_text, "P2P 直连")
                            } else if path_kind == "RELAY" {
                                (p.warning_soft, p.warning_text, "中继转发")
                            } else {
                                (p.accent_soft, p.accent_text, path_kind.as_str())
                            };
                            pill_badge(ui, label, bg, fg);
                            ui.label(
                                egui::RichText::new(format!("往返延迟 {rtt_ms:.2} ms")).strong(),
                            );
                            ui.label(
                                egui::RichText::new(path_detail)
                                    .monospace()
                                    .color(p.text_muted)
                                    .size(11.5),
                            );
                        });
                        if !host_note.is_empty() {
                            ui.label(
                                egui::RichText::new(host_note)
                                    .monospace()
                                    .color(p.text_muted)
                                    .size(11.5),
                            );
                        }
                    });
                }
            }

            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(
                    "远控快捷键（macOS 右Option / Win 右Ctrl）：1..4 切屏 · Z 缩放 · S 截图 · V 仅观看 · M 静音 · R 关键帧 · W 唤醒 · K 键位 · 拖入文件/文件夹直传",
                )
                .color(p.text_muted)
                .size(11.5),
            );
        });

        // Adaptive 2-column Pinned / Recent Devices Grid (never squeezes 4 cols at 900x600)
        ui.add_space(10.0);
        let top_indices = self.state.top_device_indices(4);
        let mut quick_action: Option<(String, bool, bool)> = None;
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("常用设备快捷入口").strong().size(14.5));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("管理全部设备 →").clicked() {
                        self.tab = NavTab::Devices;
                    }
                });
            });
            ui.add_space(6.0);
            if top_indices.is_empty() {
                subtle_card_frame(ui, p).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("尚未收藏常用设备，可在设备簿中添加并置顶高频主机。")
                                .color(p.text_muted),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("+ 添加首台设备").clicked() {
                                self.tab = NavTab::Devices;
                            }
                        });
                    });
                });
            } else {
                let cols_n = if ui.available_width() >= 560.0 { 2 } else { 1 };
                for chunk in top_indices.chunks(cols_n) {
                    ui.columns(cols_n, |cols| {
                        for (slot, &idx) in chunk.iter().enumerate() {
                            let dev = &self.state.devices()[idx];
                            subtle_card_frame(&cols[slot], p).show(&mut cols[slot], |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    let star = if dev.pinned { "★ " } else { "" };
                                    ui.label(
                                        egui::RichText::new(format!("{star}{}", dev.name))
                                            .strong()
                                            .size(13.5),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if !dev.group.is_empty() {
                                                pill_badge(ui, &dev.group, p.accent_soft, p.accent_text);
                                            }
                                        },
                                    );
                                });
                                ui.label(
                                    egui::RichText::new(short_id(&dev.peer_id))
                                        .monospace()
                                        .color(p.text_muted)
                                        .size(11.0),
                                );
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new("远控")
                                                    .color(egui::Color32::WHITE)
                                                    .size(12.0),
                                            )
                                            .fill(p.success)
                                            .stroke(egui::Stroke::NONE),
                                        )
                                        .clicked()
                                    {
                                        quick_action = Some((dev.peer_id.clone(), false, false));
                                    }
                                    if ui.small_button("仅观看").clicked() {
                                        quick_action = Some((dev.peer_id.clone(), true, false));
                                    }
                                    if ui.small_button("文件").clicked() {
                                        quick_action = Some((dev.peer_id.clone(), false, true));
                                    }
                                });
                            });
                        }
                    });
                    ui.add_space(6.0);
                }
            }
        });

        if let Some((peer, view_only, open_files)) = quick_action {
            self.state.draft.quick_target = peer.clone();
            if open_files {
                self.tab = NavTab::Files;
                self.state.refresh_local_storage_stats();
                self.trigger_list_files(ctx, Some(&peer));
            } else {
                self.launch_remote_desktop(ctx, Some(&peer), view_only);
            }
        }

        ui.add_space(10.0);

        // Local Identity Card
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("本机节点身份（供主控端连入）").strong().size(14.5));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("复制完整连接凭证").clicked() {
                        ctx.copy_text(self.ticket.clone());
                        self.set_notice("已复制完整连接凭证到剪贴板", false);
                    }
                    if ui.small_button("复制节点 ID").clicked() {
                        ctx.copy_text(self.endpoint_id.clone());
                        self.set_notice("已复制本机节点 ID 到剪贴板", false);
                    }
                });
            });
            ui.add_space(6.0);
            subtle_card_frame(ui, p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new(&self.endpoint_id)
                        .monospace()
                        .size(13.0)
                        .color(p.text_primary),
                );
            });
            ui.add_space(4.0);
            ui.checkbox(&mut self.show_ticket, "展开查看完整连接凭证（含当前中继与候选地址）");
            if self.show_ticket {
                let mut ticket_ro = self.ticket.clone();
                ui.add_sized(
                    [ui.available_width(), 54.0],
                    egui::TextEdit::multiline(&mut ticket_ro)
                        .font(egui::TextStyle::Monospace)
                        .interactive(false),
                );
            }
        });
    }

    fn render_settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: UiPalette) {
        // Grouped Settings segmented sub-tab bar
        card_frame(ui, p)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    for (sec, label) in [
                        (SettingsSection::Network, "◎ 网络与安全"),
                        (SettingsSection::Host, "▣ 本机被控"),
                        (SettingsSection::Client, "✦ 主控偏好"),
                        (SettingsSection::System, "⚙ 系统与自启"),
                    ] {
                        let active = self.settings_section == sec;
                        let btn = if active {
                            egui::Button::new(
                                egui::RichText::new(label)
                                    .color(egui::Color32::WHITE)
                                    .strong()
                                    .size(12.5),
                            )
                            .fill(p.accent)
                            .stroke(egui::Stroke::NONE)
                        } else {
                            egui::Button::new(
                                egui::RichText::new(label)
                                    .color(p.text_primary)
                                    .size(12.5),
                            )
                        };
                        if ui.add(btn.corner_radius(egui::CornerRadius::same(6))).clicked() {
                            self.open_settings(sec);
                        }
                    }
                });
            });
        ui.add_space(10.0);
        match self.settings_section {
            SettingsSection::Network => self.render_network(ui, p),
            SettingsSection::Host => self.render_host(ui, p),
            SettingsSection::Client => self.render_client(ui, p),
            SettingsSection::System => self.render_system(ui, ctx, p),
        }
    }

    fn render_devices(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: UiPalette) {
        // Add / Edit Device Card
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let heading = if self.editing_device_idx.is_some() {
                    "编辑已保存设备"
                } else {
                    "添加新设备到设备簿"
                };
                ui.label(egui::RichText::new(heading).strong().size(15.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    pill_badge(
                        ui,
                        &format!("{} / {} 台", self.state.devices().len(), MAX_SAVED_DEVICES),
                        p.accent_soft,
                        p.accent_text,
                    );
                });
            });
            ui.add_space(8.0);

            ui.columns(2, |cols| {
                cols[0].label("设备别名");
                cols[0].add_sized(
                    [cols[0].available_width(), 28.0],
                    egui::TextEdit::singleline(&mut self.dev_form_name)
                        .hint_text("例如：公司台式机 / 家里 Mac Studio"),
                );
                cols[1].label("所属分组");
                cols[1].add_sized(
                    [cols[1].available_width(), 28.0],
                    egui::TextEdit::singleline(&mut self.dev_form_group)
                        .hint_text("例如：公司 / 家用 / 服务器"),
                );
            });
            ui.add_space(6.0);

            ui.label("远端节点 ID 或连接凭证");
            ui.add_sized(
                [ui.available_width(), 28.0],
                egui::TextEdit::singleline(&mut self.dev_form_peer_id)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("粘贴远端设备的 Endpoint ID"),
            );
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label("备注：");
                ui.add_sized(
                    [ui.available_width() - 260.0, 28.0],
                    egui::TextEdit::singleline(&mut self.dev_form_note)
                        .hint_text("可选：系统版本、用途说明等"),
                );
                ui.checkbox(&mut self.dev_form_pinned, "置顶星标");
                if ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new(if self.editing_device_idx.is_some() {
                                "更新设备"
                            } else {
                                "保存设备"
                            })
                            .color(egui::Color32::WHITE)
                            .strong(),
                        )
                        .fill(p.accent)
                        .stroke(egui::Stroke::NONE),
                    )
                    .clicked()
                {
                    self.save_device_form();
                }
                if self.editing_device_idx.is_some() && ui.button("取消").clicked() {
                    self.editing_device_idx = None;
                    self.dev_form_name.clear();
                    self.dev_form_peer_id.clear();
                    self.dev_form_note.clear();
                    self.dev_form_pinned = false;
                }
            });
        });

        ui.add_space(12.0);

        // Filter bar + Device list
        let groups = self.state.device_groups();

        enum DeviceAction {
            Connect(String, bool),
            Ping(String),
            Files(String),
            AllowPeer(String),
            CopyId(String),
            TogglePin(usize),
            Edit(usize),
            Delete(usize),
        }
        let mut action: Option<DeviceAction> = None;

        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("已保存设备列表").strong().size(15.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_sized(
                        [220.0, 26.0],
                        egui::TextEdit::singleline(&mut self.device_search)
                            .hint_text("搜索别名 / 分组 / 节点 ID..."),
                    );
                });
            });
            ui.add_space(6.0);

            ui.horizontal_wrapped(|ui| {
                for g in &groups {
                    let selected = self.device_group_filter == *g;
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new(g).size(12.0))
                                .selected(selected),
                        )
                        .clicked()
                    {
                        self.device_group_filter = g.clone();
                    }
                }
            });
            ui.add_space(8.0);

            let visible_indices = self.state.visible_device_indices(&self.device_group_filter, &self.device_search);

            if visible_indices.is_empty() {
                subtle_card_frame(ui, p).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        egui::RichText::new("暂无匹配的设备，请在上方添加常用远端节点。")
                            .color(p.text_muted),
                    );
                });
            } else {
                for idx in visible_indices {
                    let dev = &self.state.devices()[idx];
                    subtle_card_frame(ui, p).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            if ui
                                .small_button(if dev.pinned { "★" } else { "☆" })
                                .clicked()
                            {
                                action = Some(DeviceAction::TogglePin(idx));
                            }
                            ui.label(egui::RichText::new(&dev.name).strong().size(14.5));
                            if !dev.group.is_empty() {
                                pill_badge(ui, &dev.group, p.accent_soft, p.accent_text);
                            }
                            if dev.last_connected_unix > 0 {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "最近连接：{}",
                                        format_relative_time(dev.last_connected_unix)
                                    ))
                                    .color(p.text_muted)
                                    .size(11.5),
                                );
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new("连接远控")
                                                    .color(egui::Color32::WHITE)
                                                    .strong()
                                                    .size(12.0),
                                            )
                                            .fill(p.success)
                                            .stroke(egui::Stroke::NONE),
                                        )
                                        .clicked()
                                    {
                                        action = Some(DeviceAction::Connect(
                                            dev.peer_id.clone(),
                                            false,
                                        ));
                                    }
                                    if ui.small_button("仅观看").clicked() {
                                        action = Some(DeviceAction::Connect(
                                            dev.peer_id.clone(),
                                            true,
                                        ));
                                    }
                                    if ui.small_button("传文件").clicked() {
                                        action = Some(DeviceAction::Files(dev.peer_id.clone()));
                                    }
                                    if ui.small_button("测速").clicked() {
                                        action = Some(DeviceAction::Ping(dev.peer_id.clone()));
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(&dev.peer_id)
                                    .monospace()
                                    .color(p.text_muted)
                                    .size(11.5),
                            );
                            if !dev.note.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!("· {}", dev.note))
                                        .color(p.text_muted)
                                        .size(11.5),
                                );
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("删除").clicked() {
                                        action = Some(DeviceAction::Delete(idx));
                                    }
                                    if ui.small_button("编辑").clicked() {
                                        action = Some(DeviceAction::Edit(idx));
                                    }
                                    if ui.small_button("加入白名单").clicked() {
                                        action =
                                            Some(DeviceAction::AllowPeer(dev.peer_id.clone()));
                                    }
                                    if ui.small_button("复制 ID").clicked() {
                                        action = Some(DeviceAction::CopyId(dev.peer_id.clone()));
                                    }
                                },
                            );
                        });
                    });
                    ui.add_space(6.0);
                }
            }
        });

        if let Some(act) = action {
            match act {
                DeviceAction::Connect(peer, view_only) => {
                    self.state.draft.quick_target = peer.clone();
                    self.launch_remote_desktop(ctx, Some(&peer), view_only);
                }
                DeviceAction::Ping(peer) => {
                    self.state.draft.quick_target = peer.clone();
                    self.tab = NavTab::Overview;
                    self.trigger_ping_probe(ctx, Some(&peer));
                }
                DeviceAction::Files(peer) => {
                    self.state.draft.quick_target = peer.clone();
                    self.tab = NavTab::Files;
                    self.state.refresh_local_storage_stats();
                    self.trigger_list_files(ctx, Some(&peer));
                }
                DeviceAction::AllowPeer(peer) => match self.state.add_allow_peer_and_save(peer) {
                    Ok(Some(outcome)) => {
                        self.toml_preview = truncate_utf8(outcome.rendered_toml, 65536);
                        self.set_notice("已将该设备加入本机被控白名单并热生效", false);
                    }
                    Ok(None) => self.set_notice("该设备已在本机白名单中", false),
                    Err(err) => self.set_notice(err.to_string(), true),
                }
                DeviceAction::CopyId(peer) => {
                    ctx.copy_text(peer);
                    self.set_notice("已复制设备节点 ID 到剪贴板", false);
                }
                DeviceAction::TogglePin(idx) => match self.state.toggle_device_pin(idx) {
                    Ok(Some(outcome)) => {
                        self.toml_preview = truncate_utf8(outcome.rendered_toml, 65536);
                    }
                    Ok(None) => {}
                    Err(err) => self.set_notice(err.to_string(), true),
                }
                DeviceAction::Edit(idx) => {
                    if let Some(d) = self.state.devices().get(idx).cloned() {
                        self.editing_device_idx = Some(idx);
                        self.dev_form_name = d.name;
                        self.dev_form_peer_id = d.peer_id;
                        self.dev_form_group = d.group;
                        self.dev_form_note = d.note;
                        self.dev_form_pinned = d.pinned;
                    }
                }
                DeviceAction::Delete(idx) => match self.state.delete_device(idx) {
                    Ok(Some((name, outcome))) => {
                        if self.editing_device_idx == Some(idx) {
                            self.editing_device_idx = None;
                        }
                        self.toml_preview = truncate_utf8(outcome.rendered_toml, 65536);
                        self.set_notice(format!("已从设备簿移除「{name}」"), false);
                    }
                    Ok(None) => {}
                    Err(err) => self.set_notice(err.to_string(), true),
                }
            }
        }
    }

    fn render_files(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: UiPalette) {
        // Target & Quota Toolbar Card
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("目标远端节点").strong().size(14.5));
                if !self.state.devices().is_empty() {
                    egui::ComboBox::from_id_salt("files_device_picker")
                        .selected_text("从设备簿快选...")
                        .width(170.0)
                        .show_ui(ui, |ui| {
                            let mut picked_peer: Option<String> = None;
                            for dev in self.state.devices() {
                                if ui
                                    .selectable_label(
                                        self.state.draft.quick_target == dev.peer_id,
                                        format!("{} ({})", dev.name, short_id(&dev.peer_id)),
                                    )
                                    .clicked()
                                {
                                    picked_peer = Some(dev.peer_id.clone());
                                }
                            }
                            if let Some(peer_id) = picked_peer {
                                self.state.draft.quick_target = peer_id;
                            }
                        });
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("打开本机共享目录").clicked() {
                        let dir = self.state.resolved_transfer_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        open_in_file_manager(&dir);
                    }
                    if ui.small_button("刷新本机列表").clicked() {
                        self.state.refresh_local_storage_stats();
                    }
                });
            });
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.add_sized(
                    [ui.available_width() - 146.0, 30.0],
                    egui::TextEdit::singleline(&mut self.state.draft.quick_target)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("输入远端节点 ID 或连接凭证"),
                );
                if ui
                    .add_sized(
                        [136.0, 30.0],
                        egui::Button::new(
                            egui::RichText::new("刷新远端目录")
                                .color(egui::Color32::WHITE)
                                .strong(),
                        )
                        .fill(p.accent)
                        .stroke(egui::Stroke::NONE),
                    )
                    .clicked()
                {
                    self.trigger_list_files(ctx, None);
                }
            });

            if self.tasks.transfer_busy() {
                ui.add_space(8.0);
                subtle_card_frame(ui, p).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(egui::RichText::new(self.tasks.transfer_status()).strong());
                    });
                    if let Some((done, total)) = self.tasks.transfer_progress()
                        && total > 0
                    {
                        ui.add_space(4.0);
                        let ratio = (done as f32 / total as f32).clamp(0.0, 1.0);
                        ui.add(
                            egui::ProgressBar::new(ratio)
                                .show_percentage()
                                .desired_height(14.0),
                        );
                    }
                });
            }
        });

        ui.add_space(12.0);

        let mut download_req: Option<String> = None;
        let mut upload_req: Option<PathBuf> = None;
        let shared_dir = self.state.resolved_transfer_dir();
        let quota_bytes = self.state.draft.host_max_transfer_dir_mb.max(16) * 1024 * 1024;
        let used_ratio = (self.state.local_shared_bytes() as f32 / quota_bytes as f32).clamp(0.0, 1.0);

        ui.columns(2, |cols| {
            // Left: Remote shared directory
            card_frame(&cols[0], p).show(&mut cols[0], |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("远端共享目录（点击下载）").strong().size(14.5));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_sized(
                            [130.0, 22.0],
                            egui::TextEdit::singleline(&mut self.remote_file_filter)
                                .hint_text("筛选..."),
                        );
                    });
                });
                ui.add_space(6.0);

                match self.tasks.remote_files().clone() {
                    RemoteFilesState::Idle => {
                        ui.label(
                            egui::RichText::new("点击上方「刷新远端目录」查看远端共享文件。")
                                .color(p.text_muted),
                        );
                    }
                    RemoteFilesState::Loading(msg) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(msg);
                        });
                    }
                    RemoteFilesState::Err(err) => {
                        ui.colored_label(p.danger_text, err);
                    }
                    RemoteFilesState::Loaded { dir, files } => {
                        ui.label(
                            egui::RichText::new(format!("远端路径：{dir}（{} 个文件）", files.len()))
                                .color(p.text_muted)
                                .size(11.5),
                        );
                        ui.add_space(4.0);
                        let kw = self.remote_file_filter.trim().to_ascii_lowercase();
                        egui::ScrollArea::vertical()
                            .id_salt("remote_files_scroll")
                            .max_height(260.0)
                            .show(ui, |ui| {
                                let filtered: Vec<&FileRow> = files
                                    .iter()
                                    .filter(|f| {
                                        kw.is_empty()
                                            || f.name.to_ascii_lowercase().contains(&kw)
                                    })
                                    .collect();
                                if filtered.is_empty() {
                                    ui.label(
                                        egui::RichText::new("目录为空或无匹配文件")
                                            .color(p.text_muted),
                                    );
                                } else {
                                    for f in filtered {
                                        subtle_card_frame(ui, p).show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.horizontal(|ui| {
                                                ui.vertical(|ui| {
                                                    ui.label(
                                                        egui::RichText::new(&f.name)
                                                            .monospace()
                                                            .size(12.5),
                                                    );
                                                    ui.label(
                                                        egui::RichText::new(format_bytes(f.size))
                                                            .color(p.text_muted)
                                                            .size(11.0),
                                                    );
                                                });
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if ui
                                                            .add_enabled(
                                                                !self.tasks.transfer_busy(),
                                                                egui::Button::new("下载"),
                                                            )
                                                            .clicked()
                                                        {
                                                            download_req = Some(f.name.clone());
                                                        }
                                                    },
                                                );
                                            });
                                        });
                                        ui.add_space(4.0);
                                    }
                                }
                            });
                    }
                }
            });

            // Right: Local shared directory & custom file push
            card_frame(&cols[1], p).show(&mut cols[1], |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("本机共享目录（点击上传）").strong().size(14.5));
                ui.add_space(4.0);
                ui.add(
                    egui::ProgressBar::new(used_ratio)
                        .text(format!(
                            "共享配额：{} / {} MiB",
                            format_bytes(self.state.local_shared_bytes()),
                            self.state.draft.host_max_transfer_dir_mb
                        ))
                        .desired_height(16.0),
                );
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.add_sized(
                        [ui.available_width() - 88.0, 26.0],
                        egui::TextEdit::singleline(&mut self.custom_upload_path)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("或输入任意本地文件/目录路径直接上传..."),
                    );
                    if ui
                        .add_enabled(!self.tasks.transfer_busy(), egui::Button::new("上传文件"))
                        .clicked()
                    {
                        let p_str = self.custom_upload_path.trim().trim_matches('"');
                        if !p_str.is_empty() {
                            upload_req = Some(PathBuf::from(p_str));
                        }
                    }
                });
                ui.add_space(6.0);

                egui::ScrollArea::vertical()
                    .id_salt("local_files_scroll")
                    .max_height(230.0)
                    .show(ui, |ui| {
                        if self.state.local_files().is_empty() {
                            ui.label(
                                egui::RichText::new(
                                    "本机共享目录为空，可将待发送文件放入共享目录后点击上传。",
                                )
                                .color(p.text_muted),
                            );
                        } else {
                            for f in self.state.local_files() {
                                subtle_card_frame(ui, p).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.label(
                                                egui::RichText::new(&f.name)
                                                    .monospace()
                                                    .size(12.5),
                                            );
                                            ui.label(
                                                egui::RichText::new(format_bytes(f.size))
                                                    .color(p.text_muted)
                                                    .size(11.0),
                                            );
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui
                                                    .add_enabled(
                                                        !self.tasks.transfer_busy(),
                                                        egui::Button::new("上传"),
                                                    )
                                                    .clicked()
                                                {
                                                    upload_req = Some(shared_dir.join(&f.name));
                                                }
                                            },
                                        );
                                    });
                                });
                                ui.add_space(4.0);
                            }
                        }
                    });
            });
        });

        if let Some(name) = download_req {
            self.trigger_pull_file(ctx, name);
        } else if let Some(path) = upload_req {
            self.trigger_push_file(ctx, path);
        }

        // Transfer History
        ui.add_space(12.0);
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "最近传输记录（最多保留 {} 条）",
                        MAX_TRANSFER_HISTORY
                    ))
                    .strong()
                    .size(14.5),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !self.tasks.transfer_history().is_empty() && ui.small_button("清空记录").clicked() {
                        self.tasks.clear_transfer_history();
                    }
                });
            });
            ui.add_space(6.0);
            if self.tasks.transfer_history().is_empty() {
                ui.label(egui::RichText::new("本次会话尚无文件传输记录。").color(p.text_muted));
            } else {
                for rec in self.tasks.transfer_history() {
                    ui.horizontal_wrapped(|ui| {
                        let (dir_lbl, bg, fg) = if rec.is_upload {
                            ("↑ 上传", p.accent_soft, p.accent_text)
                        } else {
                            ("↓ 下载", p.success_soft, p.success_text)
                        };
                        pill_badge(ui, dir_lbl, bg, fg);
                        ui.label(egui::RichText::new(&rec.filename).monospace().strong());
                        if rec.ok {
                            ui.label(format_bytes(rec.bytes));
                            ui.label(
                                egui::RichText::new(format!(
                                    "耗时 {:.2}s · {}",
                                    rec.elapsed_secs, rec.detail
                                ))
                                .color(p.text_muted)
                                .size(12.0),
                            );
                        } else {
                            ui.colored_label(p.danger_text, &rec.detail);
                        }
                    });
                    ui.add_space(3.0);
                }
            }
        });
    }

    fn render_network(&mut self, ui: &mut egui::Ui, p: UiPalette) {
        let posture = self.state.security_posture();
        let (has_relay, has_token, has_allowlist) = (posture.has_relay, posture.has_token, posture.has_allowlist);
        ui.columns(3, |cols| {
            for (idx, (ok, title, desc)) in [
                (
                    has_relay,
                    "私有中继隔离",
                    if has_relay {
                        "已启用自建中继"
                    } else {
                        "当前使用公共中继"
                    },
                ),
                (
                    has_token,
                    "会话访问口令",
                    if has_token {
                        "已开启口令校验"
                    } else {
                        "未设置口令，建议开启"
                    },
                ),
                (
                    has_allowlist,
                    "节点白名单",
                    if has_allowlist {
                        "已限制允许连入节点"
                    } else {
                        "未设置白名单"
                    },
                ),
            ]
            .into_iter()
            .enumerate()
            {
                card_frame(&cols[idx], p).show(&mut cols[idx], |ui| {
                    ui.set_width(ui.available_width());
                    let (bg, fg, badge) = if ok {
                        (p.success_soft, p.success, "已启用")
                    } else {
                        (p.warning_soft, p.warning, "待加固")
                    };
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(title).strong().size(14.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            pill_badge(ui, badge, bg, fg);
                        });
                    });
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(desc).color(p.text_muted).size(12.0));
                });
            }
        });

        ui.add_space(12.0);
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new("公共网络与身份配置").strong().size(15.0));
            ui.label(
                egui::RichText::new("修改中继地址或私钥路径后，保存并重启 MeshDesk 生效")
                    .color(p.text_muted)
                    .size(12.0),
            );
            ui.add_space(10.0);

            ui.label("自建中继地址");
            if ui
                .add_sized(
                    [ui.available_width(), 30.0],
                    egui::TextEdit::singleline(&mut self.state.draft.relay_url_str)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("填写 Linux 中继管理台发布的中继地址，留空则使用公共中继"),
                )
                .changed()
            {
                self.state.mark_dirty();
            }
            ui.add_space(10.0);

            ui.label("节点私钥路径");
            if ui
                .add_sized(
                    [ui.available_width(), 30.0],
                    egui::TextEdit::singleline(&mut self.state.draft.key_path_str)
                        .font(egui::TextStyle::Monospace),
                )
                .changed()
            {
                self.state.mark_dirty();
            }
            ui.label(
                egui::RichText::new("相对路径自动保存在系统标准应用数据目录内")
                    .color(p.text_muted)
                    .size(11.5),
            );
            ui.add_space(10.0);

            ui.label("全局会话访问口令");
            ui.horizontal(|ui| {
                if ui
                    .add_sized(
                        [ui.available_width() - 172.0, 30.0],
                        egui::TextEdit::singleline(&mut self.state.draft.access_token_str)
                            .password(!self.show_access_token)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("留空表示不启用口令校验"),
                    )
                    .changed()
                {
                    self.state.mark_dirty();
                }
                if ui
                    .button(if self.show_access_token { "隐藏" } else { "显示" })
                    .clicked()
                {
                    self.show_access_token = !self.show_access_token;
                }
                if ui.button("随机生成").clicked() {
                    self.state.draft.access_token_str = generate_random_token(24);
                    self.show_access_token = true;
                    self.state.mark_dirty();
                    self.set_notice("已生成 24 位随机强口令，请点击【保存配置】", false);
                }
            });
        });
    }

    fn render_host(&mut self, ui: &mut egui::Ui, p: UiPalette) {
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("被控服务能力开关").strong().size(15.0));
                pill_badge(ui, "保存即热重载", p.success_soft, p.success_text);
            });
            ui.add_space(8.0);

            if ui
                .checkbox(&mut self.state.draft.host_enabled, "主控连接时同步开启本机被控服务（双向互控）")
                .changed()
            {
                self.state.mark_dirty();
            }
            if ui
                .checkbox(&mut self.state.draft.host_allow_input, "允许远端键鼠输入控制（关闭则仅观看）")
                .changed()
            {
                self.state.mark_dirty();
            }
            if ui
                .checkbox(&mut self.state.draft.host_file_transfer, "启用独立 QUIC 文件传输服务（带 CRC32 校验）")
                .changed()
            {
                self.state.mark_dirty();
            }
            if ui
                .checkbox(&mut self.state.draft.host_clipboard, "启用双向剪贴板文本同步")
                .changed()
            {
                self.state.mark_dirty();
            }
            if ui
                .checkbox(&mut self.state.draft.host_audio, "启用实时桌面音频采集回传")
                .changed()
            {
                self.state.mark_dirty();
            }
        });

        ui.add_space(12.0);
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("画面、共享目录配额与白名单").strong().size(15.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("刷新显示器").clicked() {
                        self.tasks.refresh_monitors_async(None);
                        self.set_notice("正在刷新本机显示器列表...", false);
                    }
                });
            });
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.label("默认共享显示器：");
                let selected_label = self
                    .tasks
                    .monitors()
                    .iter()
                    .find(|m| m.index == self.state.draft.host_monitor)
                    .map(|m| {
                        format!(
                            "[{}] {} ({}×{}){}",
                            m.index,
                            m.name,
                            m.width,
                            m.height,
                            if m.is_primary { " · 主屏" } else { "" }
                        )
                    })
                    .unwrap_or_else(|| format!("[{}] 默认显示器", self.state.draft.host_monitor));

                egui::ComboBox::from_id_salt("host_monitor_combo")
                    .selected_text(selected_label)
                    .width(340.0)
                    .show_ui(ui, |ui| {
                        if self.tasks.monitors().is_empty() {
                            if ui
                                .selectable_value(&mut self.state.draft.host_monitor, 0, "[0] 默认主显示器")
                                .changed()
                            {
                                self.state.mark_dirty();
                            }
                        } else {
                            for m in self.tasks.monitors() {
                                let text = format!(
                                    "[{}] {} ({}×{}){}",
                                    m.index,
                                    m.name,
                                    m.width,
                                    m.height,
                                    if m.is_primary { " · 主屏" } else { "" }
                                );
                                if ui
                                    .selectable_value(&mut self.state.draft.host_monitor, m.index, text)
                                    .changed()
                                {
                                    self.state.mark_dirty();
                                }
                            }
                        }
                    });
            });
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.label("默认最大编码码率：");
                if ui
                    .add(
                        egui::Slider::new(&mut self.state.draft.host_bitrate_kbps, 500..=20000)
                            .suffix(" kbps"),
                    )
                    .changed()
                {
                    self.state.mark_dirty();
                }
            });
            ui.add_space(8.0);

            ui.label("文件传输共享目录");
            if ui
                .add_sized(
                    [ui.available_width(), 28.0],
                    egui::TextEdit::singleline(&mut self.state.draft.host_transfer_dir)
                        .font(egui::TextStyle::Monospace),
                )
                .changed()
            {
                self.state.mark_dirty();
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("单文件上传上限：");
                if ui
                    .add(
                        egui::DragValue::new(&mut self.state.draft.host_max_upload_mb)
                            .range(1..=4096)
                            .suffix(" MiB"),
                    )
                    .changed()
                {
                    self.state.mark_dirty();
                }
                ui.add_space(16.0);
                ui.label("共享目录磁盘配额：");
                if ui
                    .add(
                        egui::DragValue::new(&mut self.state.draft.host_max_transfer_dir_mb)
                            .range(16..=16384)
                            .suffix(" MiB"),
                    )
                    .changed()
                {
                    self.state.mark_dirty();
                }
            });
            ui.add_space(8.0);

            ui.label("被控端独立访问口令覆盖（可选，留空沿用公共口令）");
            ui.horizontal(|ui| {
                if ui
                    .add_sized(
                        [ui.available_width() - 78.0, 28.0],
                        egui::TextEdit::singleline(&mut self.state.draft.host_access_token)
                            .password(!self.show_host_token)
                            .font(egui::TextStyle::Monospace),
                    )
                    .changed()
                {
                    self.state.mark_dirty();
                }
                if ui
                    .button(if self.show_host_token { "隐藏" } else { "显示" })
                    .clicked()
                {
                    self.show_host_token = !self.show_host_token;
                }
            });
            ui.add_space(10.0);

            ui.label(format!(
                "允许连入本机的节点白名单（当前 {} 个）",
                self.state.allow_peers().len()
            ));
            ui.horizontal(|ui| {
                let edit = ui.add_sized(
                    [ui.available_width() - 82.0, 28.0],
                    egui::TextEdit::singleline(&mut self.new_allow_peer)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("粘贴远端节点 ID（支持逗号分隔批量添加）"),
                );
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if enter || ui.button("添加").clicked() {
                    self.state.add_allow_peers_raw(&self.new_allow_peer);
                    self.new_allow_peer.clear();
                }
            });

            if self.state.allow_peers().is_empty() {
                ui.label(
                    egui::RichText::new("白名单为空时不限制来源节点（建议至少配置访问口令）")
                        .color(p.text_muted)
                        .size(11.5),
                );
            } else {
                ui.add_space(6.0);
                let mut remove_idx = None;
                ui.horizontal_wrapped(|ui| {
                    for (idx, peer) in self.state.allow_peers().iter().enumerate() {
                        subtle_card_frame(ui, p).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(peer).monospace().size(12.0));
                                if ui.small_button("×").clicked() {
                                    remove_idx = Some(idx);
                                }
                            });
                        });
                    }
                });
                if let Some(idx) = remove_idx {
                    self.state.remove_allow_peer(idx);
                }
            }
        });
    }

    fn render_client(&mut self, ui: &mut egui::Ui, p: UiPalette) {
        // Preset cards
        ui.columns(4, |cols| {
            for (idx, (title, sub, mw, fps, br)) in [
                ("低带宽省流", "1280px · 20帧 · 1.5M", 1280u16, 20u8, 1500u32),
                ("均衡推荐", "原生 · 30帧 · 8M", 0, 30, 8000),
                ("办公高清", "1920px · 30帧 · 8M", 1920, 30, 8000),
                ("原生高帧", "原生 · 60帧 · 16M", 0, 60, 16000),
            ]
            .into_iter()
            .enumerate()
            {
                let active = self.state.draft.client_max_width == mw
                    && self.state.draft.client_fps == fps
                    && self.state.draft.client_bitrate_kbps == br;
                let mut frame = card_frame(&cols[idx], p);
                if active {
                    frame = frame.stroke(egui::Stroke::new(1.5_f32, p.accent));
                }
                frame.show(&mut cols[idx], |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(egui::RichText::new(title).strong().size(14.0));
                    ui.label(egui::RichText::new(sub).color(p.text_muted).size(11.5));
                    ui.add_space(6.0);
                    if ui
                        .add(egui::Button::new(if active { "当前生效" } else { "应用预设" }).selected(active))
                        .clicked()
                    {
                        self.apply_preset(mw, fps, br, false, title);
                    }
                });
            }
        });

        ui.add_space(12.0);
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new("主控连接与画面细节").strong().size(15.0));
            ui.add_space(8.0);

            ui.label("默认远端节点 ID");
            if ui
                .add_sized(
                    [ui.available_width(), 28.0],
                    egui::TextEdit::singleline(&mut self.state.draft.client_peer_id)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("留空则启动 MeshDesk 时默认进入桌面控制台"),
                )
                .changed()
            {
                self.state.mark_dirty();
            }
            ui.add_space(8.0);

            ui.label("主控端独立访问口令覆盖（可选，留空沿用公共口令）");
            ui.horizontal(|ui| {
                if ui
                    .add_sized(
                        [ui.available_width() - 78.0, 28.0],
                        egui::TextEdit::singleline(&mut self.state.draft.client_access_token)
                            .password(!self.show_client_token)
                            .font(egui::TextStyle::Monospace),
                    )
                    .changed()
                {
                    self.state.mark_dirty();
                }
                if ui
                    .button(if self.show_client_token { "隐藏" } else { "显示" })
                    .clicked()
                {
                    self.show_client_token = !self.show_client_token;
                }
            });
            ui.add_space(10.0);

            ui.horizontal_wrapped(|ui| {
                ui.label("最大编码宽度：");
                let width_label = match self.state.draft.client_max_width {
                    0 => "0（远端原生分辨率）".to_string(),
                    w => format!("{w} px"),
                };
                egui::ComboBox::from_id_salt("client_max_width_combo")
                    .selected_text(width_label)
                    .show_ui(ui, |ui| {
                        for (val, label) in [
                            (0u16, "0（远端原生分辨率）"),
                            (1280, "1280 px（流畅均衡）"),
                            (1600, "1600 px（高清）"),
                            (1920, "1920 px（1080p）"),
                            (2560, "2560 px（2K 超清）"),
                            (3840, "3840 px（4K 原生）"),
                        ] {
                            if ui
                                .selectable_value(&mut self.state.draft.client_max_width, val, label)
                                .changed()
                            {
                                self.state.mark_dirty();
                            }
                        }
                    });

                ui.add_space(12.0);
                ui.label("初始远端显示器编号：");
                if ui
                    .add(egui::DragValue::new(&mut self.state.draft.client_monitor).range(0..=15))
                    .changed()
                {
                    self.state.mark_dirty();
                }

                ui.add_space(12.0);
                ui.label("截图目录磁盘配额：");
                if ui
                    .add(
                        egui::DragValue::new(&mut self.state.draft.client_max_screenshots_mb)
                            .range(10..=4096)
                            .suffix(" MiB"),
                    )
                    .changed()
                {
                    self.state.mark_dirty();
                }
            });
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.label("目标帧率：");
                if ui
                    .add(egui::Slider::new(&mut self.state.draft.client_fps, 5..=60).suffix(" 帧/秒"))
                    .changed()
                {
                    self.state.mark_dirty();
                }
            });
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label("初始码率上限：");
                if ui
                    .add(
                        egui::Slider::new(&mut self.state.draft.client_bitrate_kbps, 500..=20000)
                            .suffix(" kbps"),
                    )
                    .changed()
                {
                    self.state.mark_dirty();
                }
            });
            ui.add_space(10.0);

            if ui
                .checkbox(&mut self.state.draft.client_view_only, "默认仅观看模式（不发送键鼠事件）")
                .changed()
            {
                self.state.mark_dirty();
            }
            if ui
                .checkbox(&mut self.state.draft.client_clipboard, "启用双向剪贴板同步")
                .changed()
            {
                self.state.mark_dirty();
            }
            if ui
                .checkbox(&mut self.state.draft.client_audio, "接收并播放远端实时音频")
                .changed()
            {
                self.state.mark_dirty();
            }
            if ui
                .checkbox(&mut self.state.draft.client_auto_reconnect, "断线自动重连")
                .changed()
            {
                self.state.mark_dirty();
            }
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);
            ui.label(egui::RichText::new("窗口自适应与分辨率设置").strong());
            if ui
                .checkbox(
                    &mut self.state.draft.client_auto_aspect_snap,
                    "窗口自动贴合远端画面比例（消除黑边）",
                )
                .changed()
            {
                self.state.mark_dirty();
            }
            ui.horizontal(|ui| {
                ui.label("视口缩放滤镜：");
                let cur_label = match self.state.draft.client_scale_filter.as_str() {
                    "nearest" => "锐利最近邻",
                    "bilinear" => "双线性平滑",
                    _ => "自动（SWAR 双线性 + 2× 快路径）",
                };
                egui::ComboBox::from_id_salt("client_scale_filter_combo")
                    .selected_text(cur_label)
                    .show_ui(ui, |ui| {
                        for (val, label) in [
                            ("auto", "自动（SWAR 双线性 + 2× 快路径）"),
                            ("nearest", "锐利最近邻"),
                            ("bilinear", "双线性平滑"),
                        ] {
                            if ui
                                .selectable_value(
                                    &mut self.state.draft.client_scale_filter,
                                    val.to_string(),
                                    label,
                                )
                                .changed()
                            {
                                self.state.mark_dirty();
                            }
                        }
                    });
            });
            if ui
                .checkbox(
                    &mut self.state.draft.client_match_host_display_mode,
                    "连接后自动匹配被控端物理分辨率（默认关闭，断连自动还原）",
                )
                .changed()
            {
                self.state.mark_dirty();
            }
            ui.horizontal(|ui| {
                ui.label("手动指定远端分辨率：");
                let cur_res = if self
                    .state
                    .draft
                    .client_preferred_remote_resolution
                    .trim()
                    .is_empty()
                {
                    "自动（跟随窗口）"
                } else {
                    self.state.draft.client_preferred_remote_resolution.as_str()
                };
                egui::ComboBox::from_id_salt("client_preferred_remote_res_combo")
                    .selected_text(cur_res)
                    .show_ui(ui, |ui| {
                        for (val, label) in [
                            ("", "自动（跟随窗口）"),
                            ("1280x720", "1280×720 (16:9)"),
                            ("1440x900", "1440×900 (16:10)"),
                            ("1600x900", "1600×900 (16:9)"),
                            ("1920x1080", "1920×1080 (16:9)"),
                            ("1920x1200", "1920×1200 (16:10)"),
                            ("2560x1440", "2560×1440 (16:9)"),
                            ("2560x1600", "2560×1600 (16:10)"),
                            ("3840x2160", "3840×2160 (4K)"),
                        ] {
                            if ui
                                .selectable_value(
                                    &mut self.state.draft.client_preferred_remote_resolution,
                                    val.to_string(),
                                    label,
                                )
                                .changed()
                            {
                                self.state.mark_dirty();
                            }
                        }
                    });
            });
        });
    }

    fn render_system(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: UiPalette) {
        // Autostart Card
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("系统开机后台自启").strong().size(15.0));
                let (bg, fg) = if self.tasks.autostart().running {
                    (p.success_soft, p.success_text)
                } else if self.tasks.autostart().installed {
                    (p.warning_soft, p.warning_text)
                } else {
                    (p.accent_soft, p.accent_text)
                };
                pill_badge(ui, &self.tasks.autostart().state, bg, fg);
            });
            ui.label(
                egui::RichText::new("在图形桌面会话中静默运行后台被控服务，无窗口弹窗，异常退出自动重启")
                    .color(p.text_muted)
                    .size(12.0),
            );
            ui.add_space(6.0);
            ui.label(egui::RichText::new(&self.tasks.autostart().detail).size(12.5));
            ui.add_space(10.0);

            ui.horizontal(|ui| {
                let can_install = self.tasks.autostart().supported && !self.tasks.autostart_busy();
                let can_uninstall =
                    self.tasks.autostart().supported && self.tasks.autostart().installed && !self.tasks.autostart_busy();

                if ui
                    .add_enabled(
                        can_install,
                        egui::Button::new(
                            egui::RichText::new("开启并立即启动后台自启")
                                .color(egui::Color32::WHITE)
                                .strong(),
                        )
                        .fill(p.accent)
                        .stroke(egui::Stroke::NONE),
                    )
                    .clicked()
                {
                    self.tasks.start_autostart_install(self.explicit_config.clone(), repaint_hook(ctx));
                }
                if ui
                    .add_enabled(can_uninstall, egui::Button::new("停止并卸载后台自启"))
                    .clicked()
                {
                    self.tasks.start_autostart_uninstall(repaint_hook(ctx));
                }
                if ui.button("刷新状态").clicked() {
                    self.tasks.refresh_autostart_async(Some(repaint_hook(ctx)));
                }
            });
        });

        ui.add_space(12.0);

        // Storage & Resource Governance Card
        let shared_quota = self.state.draft.host_max_transfer_dir_mb.max(16) * 1024 * 1024;
        let shared_ratio = (self.state.local_shared_bytes() as f32 / shared_quota as f32).clamp(0.0, 1.0);
        let shots_quota = self.state.draft.client_max_screenshots_mb.max(10) * 1024 * 1024;
        let shots_ratio = (self.state.screenshots_bytes() as f32 / shots_quota as f32).clamp(0.0, 1.0);

        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("本机磁盘配额与资源治理").strong().size(15.0));
                pill_badge(ui, "低占用模式已启用", p.success_soft, p.success_text);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("一键清理缓存与残留分片").clicked() {
                        self.run_manual_cleanup();
                    }
                    if ui.small_button("打开数据目录").clicked() {
                        let d = default_data_dir();
                        let _ = std::fs::create_dir_all(&d);
                        open_in_file_manager(&d);
                    }
                    if ui.small_button("打开截图目录").clicked() {
                        let d = self.state.resolved_screenshots_dir();
                        let _ = std::fs::create_dir_all(&d);
                        open_in_file_manager(&d);
                    }
                });
            });
            ui.add_space(8.0);

            ui.columns(2, |cols| {
                cols[0].label(
                    egui::RichText::new(format!(
                        "共享文件目录：{} / {} MiB",
                        format_bytes(self.state.local_shared_bytes()),
                        self.state.draft.host_max_transfer_dir_mb
                    ))
                    .size(12.5),
                );
                cols[0].add(egui::ProgressBar::new(shared_ratio).desired_height(14.0));

                cols[1].label(
                    egui::RichText::new(format!(
                        "本地截图目录：{} / {} MiB",
                        format_bytes(self.state.screenshots_bytes()),
                        self.state.draft.client_max_screenshots_mb
                    ))
                    .size(12.5),
                );
                cols[1].add(egui::ProgressBar::new(shots_ratio).desired_height(14.0));
            });

            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(
                    "内置硬限制：异步线程池 ≤2 worker · OpenH264 ≤2 线程 · 静态画面自动降频 · 单路视频并发 · 日志上限 5 MiB",
                )
                .color(p.text_muted)
                .size(11.5),
            );
        });

        ui.add_space(12.0);

        // Danger Zone: One-Click Uninstall & Complete Cleanup Card
        card_frame(ui, p)
            .stroke(egui::Stroke::new(1.0_f32, p.danger))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("危险操作 · 一键卸载并完全清理")
                            .strong()
                            .size(15.0)
                            .color(p.danger_text),
                    );
                    pill_badge(ui, "不可撤销", p.danger_soft, p.danger_text);
                });
                ui.label(
                    egui::RichText::new(
                        "彻底停止并移除后台自启任务、删除所有配置/私钥/设备簿/共享目录/截图/日志，并卸载本机已安装的 MeshDesk 程序本体。",
                    )
                    .color(p.text_muted)
                    .size(12.0),
                );
                ui.add_space(8.0);

                if !self.confirm_uninstall_all {
                    if ui
                        .add_enabled(
                            !self.uninstall_busy,
                            egui::Button::new(
                                egui::RichText::new("一键卸载并完全清理")
                                    .color(egui::Color32::WHITE)
                                    .strong(),
                            )
                            .fill(p.danger)
                            .stroke(egui::Stroke::NONE)
                            .corner_radius(egui::CornerRadius::same(8)),
                        )
                        .clicked()
                    {
                        self.confirm_uninstall_all = true;
                    }
                } else {
                    egui::Frame::group(ui.style())
                        .fill(p.danger_soft)
                        .stroke(egui::Stroke::new(1.0_f32, p.danger))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                egui::RichText::new("请再次确认：以下内容将被永久删除且无法恢复")
                                    .color(p.danger_text)
                                    .strong()
                                    .size(13.0),
                            );
                            ui.add_space(4.0);
                            for item in describe_uninstall_targets(Some(self.state.config_path())) {
                                ui.label(
                                    egui::RichText::new(format!("• {item}"))
                                        .color(p.text_primary)
                                        .size(12.0),
                                );
                            }
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        !self.uninstall_busy,
                                        egui::Button::new(
                                            egui::RichText::new(if self.uninstall_busy {
                                                "正在彻底清理并退出..."
                                            } else {
                                                "确认彻底卸载并退出"
                                            })
                                            .color(egui::Color32::WHITE)
                                            .strong(),
                                        )
                                        .fill(p.danger)
                                        .stroke(egui::Stroke::NONE),
                                    )
                                    .clicked()
                                {
                                    self.trigger_uninstall_and_clean_all();
                                }
                                if ui
                                    .add_enabled(!self.uninstall_busy, egui::Button::new("取消"))
                                    .clicked()
                                {
                                    self.confirm_uninstall_all = false;
                                }
                            });
                        });
                }
            });

        ui.add_space(12.0);

        // Config Preview Card
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("配置文件预览 (meshdesk.toml)").strong().size(15.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("复制配置").clicked() {
                        ctx.copy_text(self.toml_preview.clone());
                        self.set_notice("已复制 meshdesk.toml 配置内容到剪贴板", false);
                    }
                    if ui.small_button("重新读取").clicked() {
                        self.toml_preview = truncate_utf8(
                            std::fs::read_to_string(self.state.config_path()).unwrap_or_else(|_| {
                                toml::to_string_pretty(self.state.saved_cfg()).unwrap_or_default()
                            }),
                            65536,
                        );
                    }
                });
            });
            ui.label(
                egui::RichText::new(self.state.config_path().display().to_string())
                    .monospace()
                    .color(p.text_muted)
                    .size(11.5),
            );
            ui.add_space(8.0);
            egui::Frame::group(ui.style())
                .fill(p.code_bg)
                .stroke(egui::Stroke::new(1.0_f32, p.border))
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .id_salt("toml_preview_scroll")
                        .max_height(220.0)
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(&self.toml_preview)
                                    .monospace()
                                    .color(p.code_fg)
                                    .size(12.0),
                            );
                        });
                });
        });
    }
}

impl eframe::App for MeshDeskApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_async_events();

        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::S)) {
            self.save_config();
        }
        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::K)) {
            self.tab = NavTab::Overview;
            self.focus_quick_target = true;
        }

        let palette = UiPalette::for_mode(self.dark_mode);
        self.render_sidebar(ctx, palette);
        self.render_topbar(ctx, palette);
        self.render_notice_bar(ctx, palette);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::group(ctx.style().as_ref())
                    .fill(palette.canvas_bg)
                    .stroke(egui::Stroke::NONE)
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ctx, |ui| {
                // Persistent Session Failure Diagnostic Banner
                let mut dismiss_session_err = false;
                if let Some((target, diag)) = &self.last_session_error {
                    egui::Frame::group(ui.style())
                        .fill(palette.danger_soft)
                        .stroke(egui::Stroke::new(1.0_f32, palette.danger))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                pill_badge(
                                    ui,
                                    &format!("连接失败 · {}", diag.stage.label_zh()),
                                    palette.danger,
                                    egui::Color32::WHITE,
                                );
                                ui.label(
                                    egui::RichText::new(&diag.summary)
                                        .color(palette.danger_text)
                                        .strong()
                                        .size(13.0),
                                );
                                ui.label(
                                    egui::RichText::new(format!("({})", short_id(target)))
                                        .monospace()
                                        .color(palette.text_muted)
                                        .size(11.5),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("关闭").clicked() {
                                            dismiss_session_err = true;
                                        }
                                    },
                                );
                            });
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(format!("排查建议：{}", diag.action_hint))
                                    .color(palette.text_primary)
                                    .size(12.0),
                            );
                            if !diag.raw_detail.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!("诊断详情：{}", diag.raw_detail))
                                        .monospace()
                                        .color(palette.text_muted)
                                        .size(11.0),
                                );
                            }
                        });
                    ui.add_space(8.0);
                }
                if dismiss_session_err {
                    self.last_session_error = None;
                }

                // Persistent Dirty / Restart-Required banners
                if self.state.dirty() {
                    egui::Frame::group(ui.style())
                        .fill(palette.warning_soft)
                        .stroke(egui::Stroke::new(1.0_f32, palette.warning))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new("有未保存的配置更改（Cmd/Ctrl+S 保存）")
                                        .color(palette.warning_text)
                                        .strong()
                                        .size(12.5),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    egui::RichText::new("立即保存")
                                                        .color(palette.warning_on_fill)
                                                        .strong()
                                                        .size(12.0),
                                                )
                                                .fill(palette.warning)
                                                .stroke(egui::Stroke::NONE),
                                            )
                                            .clicked()
                                        {
                                            self.save_config();
                                        }
                                        if ui.small_button("撤销").clicked() {
                                            self.state.discard_changes();
                                            self.set_notice("已恢复为上次保存的配置", false);
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(8.0);
                } else if self.restart_required {
                    egui::Frame::group(ui.style())
                        .fill(palette.accent_soft)
                        .stroke(egui::Stroke::new(1.0_f32, palette.accent))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new("中继地址或私钥已更新，重启 MeshDesk 后生效")
                                        .color(palette.accent_text)
                                        .strong()
                                        .size(12.5),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("知道了").clicked() {
                                            self.restart_required = false;
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(8.0);
                }

                egui::ScrollArea::vertical().show(ui, |ui| {
                    match self.tab {
                        NavTab::Overview => self.render_overview(ui, ctx, palette),
                        NavTab::Devices => self.render_devices(ui, ctx, palette),
                        NavTab::Files => self.render_files(ui, ctx, palette),
                        NavTab::Settings => self.render_settings(ui, ctx, palette),
                    }
                    ui.add_space(16.0);
                });
            });
    }
}


fn open_in_file_manager(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(path).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("explorer").arg(path).spawn();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = Command::new("xdg-open").arg(path).spawn();
    }
}

fn truncate_utf8(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

fn short_id(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    if chars.len() <= 20 {
        id.to_string()
    } else {
        let head: String = chars[..10].iter().collect();
        let tail: String = chars[chars.len() - 8..].iter().collect();
        format!("{head}…{tail}")
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn format_relative_time(ts: u64) -> String {
    let now = now_unix_secs();
    let diff = now.saturating_sub(ts);
    if diff < 60 {
        "刚刚".to_string()
    } else if diff < 3600 {
        format!("{} 分钟前", diff / 60)
    } else if diff < 86400 {
        format!("{} 小时前", diff / 3600)
    } else {
        format!("{} 天前", diff / 86400)
    }
}


fn generate_random_token(len: usize) -> String {
    const CHARS: &[u8] =
        b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%^&*";
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
        ^ (std::process::id() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let idx = (seed as usize) % CHARS.len();
        out.push(CHARS[idx] as char);
    }
    out
}
