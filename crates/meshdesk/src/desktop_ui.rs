use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, RwLock, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use eframe::egui;
use iroh::{Endpoint, RelayUrl};
use meshdesk_media::capture::ScreenCapturer;
use meshdesk_proto::{
    ALPN, ALPN_FILE, ControlMessage, Crc32, FILE_CHUNK_SIZE, FileRequest, FileResponse, read_frame,
    write_frame,
};
use meshdesk_transport::{
    config::{
        AppConfig, DEFAULT_MAX_LOG_FILE_BYTES, DEFAULT_MAX_SCREENSHOTS_MB,
        DEFAULT_MAX_TRANSFER_DIR_MB, DEFAULT_MAX_UPLOAD_FILE_MB, MAX_SAVED_DEVICES, SavedDevice,
        cleanup_stale_part_files, default_data_dir, dir_total_bytes, prune_dir_to_budget,
        resolve_data_path, save_app_config, truncate_oversized_logs,
    },
    format_ticket,
    path::inspect_active_path,
    resolve_target_addr,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Handle;
use tracing::{info, warn};

use crate::autostart::{
    AutostartStatusInfo, describe_uninstall_targets, install_autostart, query_autostart_status,
    uninstall_and_clean_all, uninstall_autostart,
};
use crate::host_service::HostRuntimeConfig;

const MAX_TRANSFER_HISTORY: usize = 30;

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
    Network,
    Host,
    Client,
    System,
}

#[derive(Debug, Clone, Copy)]
struct UiPalette {
    dark: bool,
    sidebar_bg: egui::Color32,
    canvas_bg: egui::Color32,
    card_bg: egui::Color32,
    card_alt_bg: egui::Color32,
    nav_hover: egui::Color32,
    code_bg: egui::Color32,
    code_fg: egui::Color32,
    border: egui::Color32,
    border_subtle: egui::Color32,
    text_primary: egui::Color32,
    text_muted: egui::Color32,
    accent: egui::Color32,
    accent_soft: egui::Color32,
    success: egui::Color32,
    success_soft: egui::Color32,
    warning: egui::Color32,
    warning_soft: egui::Color32,
    danger: egui::Color32,
    danger_soft: egui::Color32,
}

impl UiPalette {
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                sidebar_bg: egui::Color32::from_rgb(11, 17, 32),
                canvas_bg: egui::Color32::from_rgb(15, 23, 42),
                card_bg: egui::Color32::from_rgb(22, 32, 51),
                card_alt_bg: egui::Color32::from_rgb(17, 26, 43),
                nav_hover: egui::Color32::from_rgb(26, 37, 58),
                code_bg: egui::Color32::from_rgb(10, 15, 28),
                code_fg: egui::Color32::from_rgb(226, 232, 240),
                border: egui::Color32::from_rgb(39, 53, 79),
                border_subtle: egui::Color32::from_rgb(29, 41, 63),
                text_primary: egui::Color32::from_rgb(241, 245, 249),
                text_muted: egui::Color32::from_rgb(148, 163, 184),
                accent: egui::Color32::from_rgb(59, 130, 246),
                accent_soft: egui::Color32::from_rgb(26, 48, 86),
                success: egui::Color32::from_rgb(16, 185, 129),
                success_soft: egui::Color32::from_rgb(15, 58, 48),
                warning: egui::Color32::from_rgb(245, 158, 11),
                warning_soft: egui::Color32::from_rgb(66, 45, 16),
                danger: egui::Color32::from_rgb(239, 68, 68),
                danger_soft: egui::Color32::from_rgb(68, 25, 32),
            }
        } else {
            Self {
                dark: false,
                sidebar_bg: egui::Color32::from_rgb(248, 250, 252),
                canvas_bg: egui::Color32::from_rgb(241, 245, 249),
                card_bg: egui::Color32::WHITE,
                card_alt_bg: egui::Color32::from_rgb(248, 250, 252),
                nav_hover: egui::Color32::from_rgb(236, 241, 248),
                code_bg: egui::Color32::from_rgb(15, 23, 42),
                code_fg: egui::Color32::from_rgb(226, 232, 240),
                border: egui::Color32::from_rgb(226, 232, 240),
                border_subtle: egui::Color32::from_rgb(235, 240, 247),
                text_primary: egui::Color32::from_rgb(15, 23, 42),
                text_muted: egui::Color32::from_rgb(100, 116, 139),
                accent: egui::Color32::from_rgb(37, 99, 235),
                accent_soft: egui::Color32::from_rgb(219, 234, 254),
                success: egui::Color32::from_rgb(5, 150, 105),
                success_soft: egui::Color32::from_rgb(209, 250, 229),
                warning: egui::Color32::from_rgb(217, 119, 6),
                warning_soft: egui::Color32::from_rgb(254, 243, 199),
                danger: egui::Color32::from_rgb(220, 38, 38),
                danger_soft: egui::Color32::from_rgb(254, 226, 226),
            }
        }
    }
}

#[derive(Debug, Clone)]
struct MonitorItem {
    index: usize,
    name: String,
    width: u16,
    height: u16,
    is_primary: bool,
}

#[derive(Debug, Clone)]
struct FileRow {
    name: String,
    size: u64,
}

#[derive(Debug, Clone)]
struct TransferRecord {
    is_upload: bool,
    filename: String,
    bytes: u64,
    elapsed_secs: f64,
    ok: bool,
    detail: String,
}

#[derive(Debug, Clone)]
enum ProbeOutcome {
    Idle,
    Loading(String),
    PingOk {
        path_kind: String,
        path_detail: String,
        rtt_ms: f64,
        host_note: String,
    },
    Err(String),
}

#[derive(Debug, Clone)]
enum RemoteFilesState {
    Idle,
    Loading(String),
    Loaded { dir: String, files: Vec<FileRow> },
    Err(String),
}

enum AsyncEvent {
    Probe(ProbeOutcome),
    RemoteFiles(RemoteFilesState),
    TransferDone {
        record: TransferRecord,
        notice: (String, bool),
    },
    Autostart {
        info: AutostartStatusInfo,
        notice: Option<(String, bool)>,
    },
    Monitors(Vec<MonitorItem>),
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
    visuals.extreme_bg_color = if dark {
        egui::Color32::from_rgb(11, 17, 30)
    } else {
        egui::Color32::from_rgb(248, 250, 252)
    };
    visuals.code_bg_color = p.code_bg;
    visuals.selection.bg_fill = p.accent;
    visuals.selection.stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    visuals.window_corner_radius = egui::CornerRadius::same(12);
    visuals.window_stroke = egui::Stroke::new(1.0, p.border);
    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
    visuals.slider_trailing_fill = true;

    let r_btn = egui::CornerRadius::same(7);
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);
    visuals.widgets.noninteractive.bg_fill = p.card_bg;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, p.border_subtle);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);

    visuals.widgets.inactive.corner_radius = r_btn;
    visuals.widgets.inactive.bg_fill = if dark {
        egui::Color32::from_rgb(30, 41, 59)
    } else {
        egui::Color32::from_rgb(248, 250, 252)
    };
    visuals.widgets.inactive.weak_bg_fill = visuals.widgets.inactive.bg_fill;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, p.border);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);

    visuals.widgets.hovered.corner_radius = r_btn;
    visuals.widgets.hovered.bg_fill = if dark {
        egui::Color32::from_rgb(42, 57, 82)
    } else {
        egui::Color32::from_rgb(236, 242, 249)
    };
    visuals.widgets.hovered.weak_bg_fill = visuals.widgets.hovered.bg_fill;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, p.accent);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, p.text_primary);

    visuals.widgets.active.corner_radius = r_btn;
    visuals.widgets.active.bg_fill = p.accent;
    visuals.widgets.active.weak_bg_fill = p.accent;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, p.accent);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.5, egui::Color32::WHITE);

    visuals.widgets.open.corner_radius = r_btn;
    visuals.widgets.open.bg_fill = visuals.widgets.hovered.bg_fill;
    visuals.widgets.open.weak_bg_fill = visuals.widgets.hovered.bg_fill;
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0, p.accent);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals
}

fn configure_theme(ctx: &egui::Context, dark: bool) {
    // 同时写入深色与浅色两套主题，并显式锁定 ThemePreference，防止 Windows/macOS 系统浅色模式覆盖默认配色。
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
            color: egui::Color32::from_black_alpha(12),
        }
    };
    egui::Frame::group(ui.style())
        .fill(p.card_bg)
        .stroke(egui::Stroke::new(1.0, p.border))
        .corner_radius(egui::CornerRadius::same(11))
        .shadow(shadow)
        .outer_margin(egui::Margin {
            left: 0,
            right: 6,
            top: 0,
            bottom: 0,
        })
        .inner_margin(egui::Margin::same(15))
}

fn subtle_card_frame(ui: &egui::Ui, p: UiPalette) -> egui::Frame {
    egui::Frame::group(ui.style())
        .fill(p.card_alt_bg)
        .stroke(egui::Stroke::new(1.0, p.border_subtle))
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

/// 现代左对齐侧边栏导航项：选中时左侧带精致高亮指示条，悬浮时柔和变色。
fn nav_item_button(
    ui: &mut egui::Ui,
    p: UiPalette,
    selected: bool,
    icon: &str,
    label: &str,
) -> egui::Response {
    let desired = egui::vec2(ui.available_width(), 38.0);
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
        painter.rect_filled(rect, egui::CornerRadius::same(8), bg);

        if selected {
            let bar = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 3.0, rect.top() + 8.0),
                egui::pos2(rect.left() + 6.5, rect.bottom() - 8.0),
            );
            painter.rect_filled(bar, egui::CornerRadius::same(2), p.accent);
        }

        let icon_color = if selected { p.accent } else { p.text_muted };
        let text_color = if selected { p.accent } else { p.text_primary };

        painter.text(
            egui::pos2(rect.left() + 18.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            icon,
            egui::FontId::proportional(14.5),
            icon_color,
        );
        painter.text(
            egui::pos2(rect.left() + 42.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(13.5),
            text_color,
        );
    }
    response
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

    let stroke = egui::Stroke::new(2.6, egui::Color32::WHITE);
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
    rt_handle: Handle,
    endpoint: Endpoint,
    host_cfg: Arc<RwLock<HostRuntimeConfig>>,
    config_path: PathBuf,
    explicit_config: Option<PathBuf>,
    active_relay_url: Option<RelayUrl>,
    active_key_path: PathBuf,

    endpoint_id: String,
    ticket: String,
    saved_cfg: AppConfig,

    // UI navigation & theme
    tab: NavTab,
    dark_mode: bool,
    show_ticket: bool,
    dirty: bool,

    // Notice banner (message, is_error, created_at)
    notice: Option<(String, bool, Instant)>,

    // Quick connect & probe
    quick_target: String,
    probe: ProbeOutcome,

    // Device address book
    devices: Vec<SavedDevice>,
    device_search: String,
    device_group_filter: String,
    editing_device_idx: Option<usize>,
    dev_form_name: String,
    dev_form_peer_id: String,
    dev_form_group: String,
    dev_form_note: String,
    dev_form_pinned: bool,

    // File transfer center
    remote_files: RemoteFilesState,
    remote_file_filter: String,
    local_files: Vec<FileRow>,
    local_shared_bytes: u64,
    screenshots_bytes: u64,
    custom_upload_path: String,
    transfer_busy: bool,
    transfer_status: String,
    transfer_history: VecDeque<TransferRecord>,

    // Form fields - common
    relay_url_str: String,
    key_path_str: String,
    access_token_str: String,
    show_access_token: bool,

    // Form fields - host
    host_enabled: bool,
    host_allow_input: bool,
    host_file_transfer: bool,
    host_clipboard: bool,
    host_audio: bool,
    host_monitor: usize,
    host_transfer_dir: String,
    host_max_upload_mb: u64,
    host_max_transfer_dir_mb: u64,
    host_bitrate_kbps: u32,
    host_access_token: String,
    show_host_token: bool,
    allow_peers: Vec<String>,
    new_allow_peer: String,

    // Form fields - client
    client_peer_id: String,
    client_access_token: String,
    show_client_token: bool,
    client_max_width: u16,
    client_fps: u8,
    client_bitrate_kbps: u32,
    client_monitor: usize,
    client_view_only: bool,
    client_clipboard: bool,
    client_audio: bool,
    client_auto_reconnect: bool,
    client_max_screenshots_mb: u64,

    // System info
    monitors: Vec<MonitorItem>,
    autostart: AutostartStatusInfo,
    autostart_busy: bool,
    confirm_uninstall_all: bool,
    uninstall_busy: bool,
    toml_preview: String,

    // Async event channel
    ev_tx: mpsc::Sender<AsyncEvent>,
    ev_rx: mpsc::Receiver<AsyncEvent>,
}

impl MeshDeskApp {
    fn new(init: DesktopUiInit) -> Self {
        let endpoint_id = init.endpoint.id().to_string();
        let ticket = format_ticket(&init.endpoint).to_string();
        let (ev_tx, ev_rx) = mpsc::channel();

        let toml_preview = truncate_utf8(
            std::fs::read_to_string(&init.config_path)
                .unwrap_or_else(|_| toml::to_string_pretty(&init.app_cfg).unwrap_or_default()),
            65536,
        );

        let mut app = Self {
            rt_handle: init.rt_handle,
            endpoint: init.endpoint,
            host_cfg: init.host_cfg,
            config_path: init.config_path,
            explicit_config: init.explicit_config,
            active_relay_url: init.active_relay_url,
            active_key_path: init.active_key_path,
            endpoint_id,
            ticket,
            saved_cfg: init.app_cfg.clone(),
            tab: NavTab::Overview,
            dark_mode: true,
            show_ticket: false,
            dirty: false,
            notice: None,
            quick_target: init.app_cfg.client.peer_id.clone().unwrap_or_default(),
            probe: ProbeOutcome::Idle,
            devices: Vec::new(),
            device_search: String::new(),
            device_group_filter: "全部".to_string(),
            editing_device_idx: None,
            dev_form_name: String::new(),
            dev_form_peer_id: String::new(),
            dev_form_group: "默认".to_string(),
            dev_form_note: String::new(),
            dev_form_pinned: false,
            remote_files: RemoteFilesState::Idle,
            remote_file_filter: String::new(),
            local_files: Vec::new(),
            local_shared_bytes: 0,
            screenshots_bytes: 0,
            custom_upload_path: String::new(),
            transfer_busy: false,
            transfer_status: String::new(),
            transfer_history: VecDeque::with_capacity(MAX_TRANSFER_HISTORY),
            relay_url_str: String::new(),
            key_path_str: String::new(),
            access_token_str: String::new(),
            show_access_token: false,
            host_enabled: true,
            host_allow_input: true,
            host_file_transfer: true,
            host_clipboard: true,
            host_audio: true,
            host_monitor: 0,
            host_transfer_dir: "meshdesk-shared".to_string(),
            host_max_upload_mb: DEFAULT_MAX_UPLOAD_FILE_MB,
            host_max_transfer_dir_mb: DEFAULT_MAX_TRANSFER_DIR_MB,
            host_bitrate_kbps: 4000,
            host_access_token: String::new(),
            show_host_token: false,
            allow_peers: Vec::new(),
            new_allow_peer: String::new(),
            client_peer_id: String::new(),
            client_access_token: String::new(),
            show_client_token: false,
            client_max_width: 1280,
            client_fps: 30,
            client_bitrate_kbps: 4000,
            client_monitor: 0,
            client_view_only: false,
            client_clipboard: true,
            client_audio: true,
            client_auto_reconnect: true,
            client_max_screenshots_mb: DEFAULT_MAX_SCREENSHOTS_MB,
            monitors: Vec::new(),
            autostart: AutostartStatusInfo {
                supported: true,
                installed: false,
                running: false,
                state: "检测中...".to_string(),
                detail: String::new(),
            },
            autostart_busy: false,
            confirm_uninstall_all: false,
            uninstall_busy: false,
            toml_preview,
            ev_tx,
            ev_rx,
        };

        app.load_form_from_config(&init.app_cfg);
        app.refresh_local_storage_stats();
        app.refresh_monitors_async();
        app.refresh_autostart_async();
        app
    }

    fn load_form_from_config(&mut self, cfg: &AppConfig) {
        self.relay_url_str = cfg.relay_url.clone().unwrap_or_default();
        self.key_path_str = cfg
            .key_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "meshdesk.key".to_string());
        self.access_token_str = cfg.access_token.clone().unwrap_or_default();

        let h = &cfg.host;
        self.host_enabled = h.enabled.unwrap_or(true);
        self.host_allow_input = h.allow_input.unwrap_or(true);
        self.host_file_transfer = h.file_transfer.unwrap_or(true);
        self.host_clipboard = h.clipboard.unwrap_or(true);
        self.host_audio = h.audio.unwrap_or(true);
        self.host_monitor = h.monitor.unwrap_or(0);
        self.host_transfer_dir = h
            .transfer_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "meshdesk-shared".to_string());
        self.host_max_upload_mb = h
            .max_upload_file_mb
            .unwrap_or(DEFAULT_MAX_UPLOAD_FILE_MB)
            .clamp(1, 4096);
        self.host_max_transfer_dir_mb = h
            .max_transfer_dir_mb
            .unwrap_or(DEFAULT_MAX_TRANSFER_DIR_MB)
            .clamp(16, 16384);
        self.host_bitrate_kbps = h.bitrate_kbps.unwrap_or(4000);
        self.host_access_token = h.access_token.clone().unwrap_or_default();
        self.allow_peers = h.allow_peers.clone();

        let c = &cfg.client;
        self.client_peer_id = c.peer_id.clone().unwrap_or_default();
        if self.quick_target.trim().is_empty() && !self.client_peer_id.is_empty() {
            self.quick_target = self.client_peer_id.clone();
        }
        self.client_access_token = c.access_token.clone().unwrap_or_default();
        self.client_max_width = c.max_width.unwrap_or(1280);
        self.client_fps = c.fps.unwrap_or(30).clamp(5, 60);
        self.client_bitrate_kbps = c.bitrate_kbps.unwrap_or(4000);
        self.client_monitor = c.monitor.unwrap_or(0);
        self.client_view_only = c.view_only.unwrap_or(false);
        self.client_clipboard = c.clipboard.unwrap_or(true);
        self.client_audio = c.audio.unwrap_or(true);
        self.client_auto_reconnect = c.auto_reconnect.unwrap_or(true);
        self.client_max_screenshots_mb = c
            .max_screenshots_mb
            .unwrap_or(DEFAULT_MAX_SCREENSHOTS_MB)
            .clamp(10, 4096);

        self.devices = cfg.devices.iter().take(MAX_SAVED_DEVICES).cloned().collect();
        self.dirty = false;
    }

    fn collect_config(&self) -> AppConfig {
        let opt = |s: &str| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };
        let opt_path = |s: &str, default: &str| {
            let t = s.trim();
            Some(PathBuf::from(if t.is_empty() { default } else { t }))
        };

        let mut cfg = AppConfig::default();
        cfg.relay_url = opt(&self.relay_url_str);
        cfg.key_path = opt_path(&self.key_path_str, "meshdesk.key");
        cfg.access_token = opt(&self.access_token_str);

        cfg.host.enabled = Some(self.host_enabled);
        cfg.host.allow_peers = self
            .allow_peers
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        cfg.host.access_token = opt(&self.host_access_token);
        cfg.host.transfer_dir = opt_path(&self.host_transfer_dir, "meshdesk-shared");
        cfg.host.file_transfer = Some(self.host_file_transfer);
        cfg.host.max_upload_file_mb = Some(self.host_max_upload_mb.clamp(1, 4096));
        cfg.host.max_transfer_dir_mb = Some(self.host_max_transfer_dir_mb.clamp(16, 16384));
        cfg.host.monitor = Some(self.host_monitor);
        cfg.host.bitrate_kbps = Some(self.host_bitrate_kbps);
        cfg.host.allow_input = Some(self.host_allow_input);
        cfg.host.clipboard = Some(self.host_clipboard);
        cfg.host.audio = Some(self.host_audio);

        cfg.client.peer_id = opt(&self.client_peer_id);
        cfg.client.access_token = opt(&self.client_access_token);
        cfg.client.max_width = Some(self.client_max_width);
        cfg.client.fps = Some(self.client_fps.clamp(5, 60));
        cfg.client.bitrate_kbps = Some(self.client_bitrate_kbps);
        cfg.client.monitor = Some(self.client_monitor);
        cfg.client.view_only = Some(self.client_view_only);
        cfg.client.clipboard = Some(self.client_clipboard);
        cfg.client.audio = Some(self.client_audio);
        cfg.client.auto_reconnect = Some(self.client_auto_reconnect);
        cfg.client.max_screenshots_mb = Some(self.client_max_screenshots_mb.clamp(10, 4096));

        cfg.devices = self
            .devices
            .iter()
            .take(MAX_SAVED_DEVICES)
            .cloned()
            .collect();
        cfg
    }

    fn resolved_transfer_dir(&self) -> PathBuf {
        let raw = self.host_transfer_dir.trim();
        let rel = if raw.is_empty() {
            "meshdesk-shared"
        } else {
            raw
        };
        resolve_data_path(Path::new(rel))
    }

    fn resolved_screenshots_dir(&self) -> PathBuf {
        default_data_dir().join("screenshots")
    }

    fn refresh_local_storage_stats(&mut self) {
        let shared_dir = self.resolved_transfer_dir();
        let _ = std::fs::create_dir_all(&shared_dir);
        self.local_shared_bytes = dir_total_bytes(&shared_dir);

        let mut rows = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&shared_dir) {
            for entry in rd.flatten() {
                if let Ok(meta) = entry.metadata()
                    && meta.is_file()
                    && let Some(name) = entry.file_name().to_str()
                {
                    if name.ends_with(".meshdesk.part") {
                        continue;
                    }
                    rows.push(FileRow {
                        name: name.to_string(),
                        size: meta.len(),
                    });
                }
            }
        }
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        self.local_files = rows;

        let shots_dir = self.resolved_screenshots_dir();
        self.screenshots_bytes = dir_total_bytes(&shots_dir);
    }

    fn run_manual_cleanup(&mut self) {
        let shared_dir = self.resolved_transfer_dir();
        cleanup_stale_part_files(&shared_dir, Duration::from_secs(0));

        let shots_dir = self.resolved_screenshots_dir();
        prune_dir_to_budget(
            &shots_dir,
            ".bmp",
            self.client_max_screenshots_mb.max(10) * 1024 * 1024,
            30,
        );

        #[cfg(target_os = "macos")]
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            let log_dir = PathBuf::from(home).join("Library/Logs/meshdesk");
            truncate_oversized_logs(&log_dir, DEFAULT_MAX_LOG_FILE_BYTES);
        }
        truncate_oversized_logs(&default_data_dir().join("logs"), DEFAULT_MAX_LOG_FILE_BYTES);

        self.refresh_local_storage_stats();
        self.set_notice("已清理残留分片临时文件、超限截图与超大日志", false);
    }

    fn set_notice(&mut self, msg: impl Into<String>, is_err: bool) {
        self.notice = Some((msg.into(), is_err, Instant::now()));
    }

    fn save_config(&mut self) {
        let next_cfg = self.collect_config();
        if let Some(raw) = &next_cfg.relay_url
            && let Err(err) = raw.parse::<RelayUrl>()
        {
            self.set_notice(format!("中继地址无效：{err}"), true);
            return;
        }

        let next_host_runtime = match HostRuntimeConfig::from_app_config(&next_cfg) {
            Ok(h) => h,
            Err(err) => {
                self.set_notice(format!("被控端配置校验失败：{err}"), true);
                return;
            }
        };

        let rendered = match save_app_config(&self.config_path, &next_cfg) {
            Ok(r) => r,
            Err(err) => {
                self.set_notice(format!("保存 meshdesk.toml 失败：{err}"), true);
                return;
            }
        };

        {
            let mut guard = self.host_cfg.write().unwrap_or_else(|e| e.into_inner());
            *guard = next_host_runtime;
        }

        let active_relay_str = self.active_relay_url.as_ref().map(|u| u.to_string());
        let relay_changed = next_cfg.relay_url.as_deref() != active_relay_str.as_deref();
        let next_key = next_cfg
            .key_path
            .clone()
            .unwrap_or_else(|| PathBuf::from("meshdesk.key"));
        let key_changed = next_key != self.active_key_path;

        self.saved_cfg = next_cfg.clone();
        self.toml_preview = truncate_utf8(rendered, 65536);
        self.dirty = false;
        self.refresh_local_storage_stats();

        if relay_changed || key_changed {
            self.set_notice(
                "配置已保存（被控参数已热生效；中继地址或私钥路径变更将在重启 MeshDesk 后生效）",
                false,
            );
        } else {
            self.set_notice("配置已保存至 meshdesk.toml，被控端参数已即时热重载！", false);
        }
    }

    fn touch_device_connected(&mut self, target: &str) {
        let now = now_unix_secs();
        if let Some(dev) = self.devices.iter_mut().find(|d| d.peer_id == target) {
            dev.last_connected_unix = now;
            let cfg = self.collect_config();
            if let Ok(rendered) = save_app_config(&self.config_path, &cfg) {
                self.saved_cfg = cfg;
                self.toml_preview = truncate_utf8(rendered, 65536);
            }
        }
    }

    fn save_device_form(&mut self) {
        let name = self.dev_form_name.trim().to_string();
        let peer_id = self.dev_form_peer_id.trim().to_string();
        let group = {
            let g = self.dev_form_group.trim();
            if g.is_empty() {
                "默认".to_string()
            } else {
                g.to_string()
            }
        };
        let note = self.dev_form_note.trim().to_string();

        if name.is_empty() || peer_id.is_empty() {
            self.set_notice("请填写设备别名与远端节点 ID", true);
            return;
        }

        if let Some(idx) = self.editing_device_idx {
            if let Some(d) = self.devices.get_mut(idx) {
                d.name = name.clone();
                d.peer_id = peer_id;
                d.group = group;
                d.note = note;
                d.pinned = self.dev_form_pinned;
            }
            self.editing_device_idx = None;
        } else {
            if self.devices.len() >= MAX_SAVED_DEVICES {
                self.set_notice(
                    format!("设备簿已达到上限（{MAX_SAVED_DEVICES} 台），请先清理旧设备"),
                    true,
                );
                return;
            }
            if let Some(existing) = self.devices.iter_mut().find(|d| d.peer_id == peer_id) {
                existing.name = name.clone();
                existing.group = group;
                existing.note = note;
                existing.pinned = self.dev_form_pinned;
            } else {
                self.devices.push(SavedDevice {
                    name: name.clone(),
                    peer_id,
                    group,
                    note,
                    pinned: self.dev_form_pinned,
                    last_connected_unix: 0,
                });
            }
        }

        self.dev_form_name.clear();
        self.dev_form_peer_id.clear();
        self.dev_form_note.clear();
        self.dev_form_pinned = false;
        self.save_config();
        self.set_notice(format!("已保存设备「{name}」到设备簿"), false);
    }

    fn refresh_monitors_async(&self) {
        let tx = self.ev_tx.clone();
        std::thread::spawn(move || {
            let list = ScreenCapturer::list_monitors()
                .unwrap_or_default()
                .into_iter()
                .map(|m| MonitorItem {
                    index: m.index,
                    name: m.name,
                    width: m.width,
                    height: m.height,
                    is_primary: m.is_primary,
                })
                .collect();
            let _ = tx.send(AsyncEvent::Monitors(list));
        });
    }

    fn refresh_autostart_async(&self) {
        let tx = self.ev_tx.clone();
        std::thread::spawn(move || {
            let info = query_autostart_status().unwrap_or_else(|err| AutostartStatusInfo {
                supported: true,
                installed: false,
                running: false,
                state: "查询失败".to_string(),
                detail: err.to_string(),
            });
            let _ = tx.send(AsyncEvent::Autostart { info, notice: None });
        });
    }

    fn trigger_autostart_install(&mut self) {
        self.autostart_busy = true;
        let tx = self.ev_tx.clone();
        let cfg_opt = self.explicit_config.clone();
        std::thread::spawn(move || {
            let res = install_autostart(cfg_opt.as_ref());
            let info = query_autostart_status().unwrap_or_else(|err| AutostartStatusInfo {
                supported: true,
                installed: false,
                running: false,
                state: "查询失败".to_string(),
                detail: err.to_string(),
            });
            let notice = match res {
                Ok(()) => Some(("开机后台自启已安装并启动！".to_string(), false)),
                Err(err) => Some((format!("开启自启失败：{err}"), true)),
            };
            let _ = tx.send(AsyncEvent::Autostart { info, notice });
        });
    }

    fn trigger_uninstall_and_clean_all(&mut self) {
        if self.uninstall_busy {
            return;
        }
        self.uninstall_busy = true;
        match uninstall_and_clean_all(Some(&self.config_path)) {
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

    fn trigger_autostart_uninstall(&mut self) {
        self.autostart_busy = true;
        let tx = self.ev_tx.clone();
        std::thread::spawn(move || {
            let res = uninstall_autostart();
            let info = query_autostart_status().unwrap_or_else(|err| AutostartStatusInfo {
                supported: true,
                installed: false,
                running: false,
                state: "查询失败".to_string(),
                detail: err.to_string(),
            });
            let notice = match res {
                Ok(()) => Some(("已停止并卸载开机后台自启。".to_string(), false)),
                Err(err) => Some((format!("卸载自启失败：{err}"), true)),
            };
            let _ = tx.send(AsyncEvent::Autostart { info, notice });
        });
    }

    fn effective_relay_url(&self) -> Result<Option<RelayUrl>> {
        let raw = self.relay_url_str.trim();
        if !raw.is_empty() {
            Ok(Some(raw.parse::<RelayUrl>().context("中继地址格式无效")?))
        } else {
            Ok(self.active_relay_url.clone())
        }
    }

    fn effective_client_token(&self) -> Option<String> {
        let c = self.client_access_token.trim();
        if !c.is_empty() {
            return Some(c.to_string());
        }
        let g = self.access_token_str.trim();
        if !g.is_empty() {
            return Some(g.to_string());
        }
        None
    }

    fn active_target_str(&self) -> String {
        let q = self.quick_target.trim();
        if !q.is_empty() {
            q.to_string()
        } else {
            self.client_peer_id.trim().to_string()
        }
    }

    fn launch_remote_desktop(&mut self, override_target: Option<&str>, force_view_only: bool) {
        let target = match override_target {
            Some(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => self.active_target_str(),
        };
        if target.is_empty() {
            self.set_notice("请先输入远端节点 ID 或连接凭证", true);
            return;
        }

        let relay_parsed = match self.effective_relay_url() {
            Ok(r) => r,
            Err(err) => {
                self.set_notice(format!("{err}"), true);
                return;
            }
        };

        let is_ticket = match parse_target_auto(&target, relay_parsed.as_ref()) {
            Ok((is_t, _)) => is_t,
            Err(err) => {
                self.set_notice(format!("目标地址无效：{err}"), true);
                return;
            }
        };

        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(err) => {
                self.set_notice(format!("无法定位 meshdesk 可执行文件：{err}"), true);
                return;
            }
        };

        let mut cmd = Command::new(exe);
        cmd.arg("--no-host");
        if let Some(cfg_path) = &self.explicit_config {
            cmd.arg("--config").arg(cfg_path);
        }
        if is_ticket {
            cmd.arg("--ticket").arg(&target);
        } else {
            cmd.arg("--peer-id").arg(&target);
        }
        if let Some(relay) = relay_parsed {
            cmd.arg("--relay-url").arg(relay.to_string());
        }
        if let Some(tok) = self.effective_client_token() {
            cmd.arg("--access-token").arg(tok);
        }
        cmd.arg("--max-width").arg(self.client_max_width.to_string());
        cmd.arg("--fps").arg(self.client_fps.clamp(5, 60).to_string());
        cmd.arg("--bitrate-kbps")
            .arg(self.client_bitrate_kbps.to_string());
        cmd.arg("--monitor").arg(self.client_monitor.to_string());
        if force_view_only || self.client_view_only {
            cmd.arg("--view-only");
        }
        if !self.client_clipboard {
            cmd.arg("--no-clipboard");
        }
        if !self.client_audio {
            cmd.arg("--no-audio");
        }
        if !self.client_auto_reconnect {
            cmd.arg("--no-reconnect");
        }

        match cmd.spawn() {
            Ok(child) => {
                let pid = child.id();
                info!(pid, %target, "launched native remote desktop window");
                self.touch_device_connected(&target);
                let mode_tag = if force_view_only || self.client_view_only {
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
        let target = match override_target {
            Some(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => self.active_target_str(),
        };
        if target.is_empty() {
            self.set_notice("请先输入远端节点 ID 或连接凭证", true);
            return;
        }
        let relay = match self.effective_relay_url() {
            Ok(r) => r,
            Err(err) => {
                self.set_notice(format!("{err}"), true);
                return;
            }
        };
        let target_addr = match parse_target_auto(&target, relay.as_ref()) {
            Ok((_, addr)) => addr,
            Err(err) => {
                self.set_notice(format!("目标地址无效：{err}"), true);
                return;
            }
        };

        self.probe = ProbeOutcome::Loading("正在探测远端节点连通性与 NAT 打洞状态...".to_string());
        let ep = self.endpoint.clone();
        let tx = self.ev_tx.clone();
        let repaint = ctx.clone();

        self.rt_handle.spawn(async move {
            let res = tokio::time::timeout(Duration::from_secs(12), async move {
                let conn = ep
                    .connect(target_addr, ALPN)
                    .await
                    .context("连接远端节点失败")?;
                let (mut send, mut recv) = conn.open_bi().await.context("打开控制流失败")?;
                let t0 = Instant::now();
                let now_us = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_micros() as u64;
                write_frame(
                    &mut send,
                    &ControlMessage::Ping {
                        seq: 1,
                        sent_at_us: now_us,
                        payload: "desktop-probe".to_string(),
                    },
                )
                .await?;
                let reply = read_frame::<_, ControlMessage>(&mut recv).await?;
                let rtt_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                let snap = inspect_active_path(&conn);
                let _ = send.finish();
                conn.close(0u32.into(), b"probe done");
                let host_note = match reply {
                    Some(ControlMessage::Pong { host_note, .. }) => host_note,
                    _ => String::new(),
                };
                Ok::<_, anyhow::Error>(ProbeOutcome::PingOk {
                    path_kind: snap.kind.to_string(),
                    path_detail: snap.to_string(),
                    rtt_ms,
                    host_note,
                })
            })
            .await;

            let outcome = match res {
                Ok(Ok(ok)) => ok,
                Ok(Err(err)) => ProbeOutcome::Err(format!("探测失败：{err}")),
                Err(_) => ProbeOutcome::Err("探测超时（12 秒内未收到回应）".to_string()),
            };
            let _ = tx.send(AsyncEvent::Probe(outcome));
            repaint.request_repaint();
        });
    }

    fn trigger_list_files(&mut self, ctx: &egui::Context, override_target: Option<&str>) {
        let target = match override_target {
            Some(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => self.active_target_str(),
        };
        if target.is_empty() {
            self.set_notice("请先输入远端节点 ID 或连接凭证", true);
            return;
        }
        let relay = match self.effective_relay_url() {
            Ok(r) => r,
            Err(err) => {
                self.set_notice(format!("{err}"), true);
                return;
            }
        };
        let target_addr = match parse_target_auto(&target, relay.as_ref()) {
            Ok((_, addr)) => addr,
            Err(err) => {
                self.set_notice(format!("目标地址无效：{err}"), true);
                return;
            }
        };

        self.remote_files = RemoteFilesState::Loading("正在读取远端共享目录...".to_string());
        self.remote_file_filter.clear();
        let ep = self.endpoint.clone();
        let token = self.effective_client_token();
        let tx = self.ev_tx.clone();
        let repaint = ctx.clone();

        self.rt_handle.spawn(async move {
            let res = tokio::time::timeout(Duration::from_secs(12), async move {
                let conn = ep
                    .connect(target_addr, ALPN_FILE)
                    .await
                    .context("连接远端文件服务失败")?;
                let (mut send, mut recv) = conn.open_bi().await.context("打开文件通道失败")?;
                write_frame(&mut send, &FileRequest::List { access_token: token }).await?;
                let _ = send.finish();
                let resp = read_frame::<_, FileResponse>(&mut recv).await?;
                conn.close(0u32.into(), b"list done");
                match resp {
                    Some(FileResponse::ListResult { dir, files }) => Ok(RemoteFilesState::Loaded {
                        dir,
                        files: files
                            .into_iter()
                            .map(|f| FileRow {
                                name: f.name,
                                size: f.size,
                            })
                            .collect(),
                    }),
                    Some(FileResponse::Error { message }) => bail!("远端拒绝：{message}"),
                    other => bail!("收到非预期响应：{other:?}"),
                }
            })
            .await;

            let state = match res {
                Ok(Ok(ok)) => ok,
                Ok(Err(err)) => RemoteFilesState::Err(format!("读取失败：{err}")),
                Err(_) => RemoteFilesState::Err("读取远端文件列表超时".to_string()),
            };
            let _ = tx.send(AsyncEvent::RemoteFiles(state));
            repaint.request_repaint();
        });
    }

    fn trigger_pull_file(&mut self, ctx: &egui::Context, remote_name: String) {
        if self.transfer_busy {
            self.set_notice("当前已有文件传输任务正在进行，请稍候", true);
            return;
        }
        let target = self.active_target_str();
        if target.is_empty() {
            self.set_notice("请先指定远端节点 ID", true);
            return;
        }
        let relay = match self.effective_relay_url() {
            Ok(r) => r,
            Err(err) => {
                self.set_notice(format!("{err}"), true);
                return;
            }
        };
        let target_addr = match parse_target_auto(&target, relay.as_ref()) {
            Ok((_, addr)) => addr,
            Err(err) => {
                self.set_notice(format!("目标地址无效：{err}"), true);
                return;
            }
        };

        let dest_dir = self.resolved_transfer_dir();
        let _ = std::fs::create_dir_all(&dest_dir);

        self.transfer_busy = true;
        self.transfer_status = format!("正在下载：{remote_name} ...");

        let ep = self.endpoint.clone();
        let token = self.effective_client_token();
        let tx = self.ev_tx.clone();
        let repaint = ctx.clone();

        self.rt_handle.spawn(async move {
            let start = Instant::now();
            let res: Result<(u64, u32, PathBuf)> = async {
                let conn = ep
                    .connect(target_addr, ALPN_FILE)
                    .await
                    .context("连接远端文件服务失败")?;
                let (mut send, mut recv) = conn.open_bi().await.context("打开文件通道失败")?;
                write_frame(
                    &mut send,
                    &FileRequest::Pull {
                        filename: remote_name.clone(),
                        access_token: token,
                    },
                )
                .await?;
                let _ = send.finish();

                let (confirmed_name, total_size) = match read_frame::<_, FileResponse>(&mut recv).await? {
                    Some(FileResponse::FileMeta { filename, size }) => (filename, size),
                    Some(FileResponse::Error { message }) => bail!("远端拒绝下载：{message}"),
                    other => bail!("收到非预期响应：{other:?}"),
                };

                let safe_name = Path::new(&confirmed_name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("downloaded_file")
                    .to_string();
                let dest_path = dest_dir.join(&safe_name);
                let part_path = PathBuf::from(format!("{}.meshdesk.part", dest_path.display()));

                let mut file = tokio::fs::File::create(&part_path)
                    .await
                    .with_context(|| format!("无法创建临时文件 {}", part_path.display()))?;

                let mut buf = vec![0u8; FILE_CHUNK_SIZE];
                let mut remaining = total_size;
                let mut hasher = Crc32::new();
                while remaining > 0 {
                    let to_read = (remaining as usize).min(buf.len());
                    match recv.read(&mut buf[..to_read]).await? {
                        Some(n) if n > 0 => {
                            file.write_all(&buf[..n]).await?;
                            hasher.update(&buf[..n]);
                            remaining -= n as u64;
                        }
                        _ => {
                            drop(file);
                            let _ = tokio::fs::remove_file(&part_path).await;
                            bail!("传输中断：数据未接收完整");
                        }
                    }
                }
                file.flush().await?;
                drop(file);
                let local_crc = hasher.finalize();

                let result = match read_frame::<_, FileResponse>(&mut recv).await? {
                    Some(FileResponse::Done { bytes, crc32, .. }) => {
                        if crc32 != local_crc {
                            let _ = tokio::fs::remove_file(&part_path).await;
                            bail!("CRC32 校验不一致");
                        }
                        tokio::fs::rename(&part_path, &dest_path).await?;
                        Ok((bytes, crc32, dest_path))
                    }
                    Some(FileResponse::Error { message }) => {
                        let _ = tokio::fs::remove_file(&part_path).await;
                        bail!("远端错误：{message}");
                    }
                    other => {
                        let _ = tokio::fs::remove_file(&part_path).await;
                        bail!("非预期完成响应：{other:?}");
                    }
                };
                conn.close(0u32.into(), b"pull done");
                result
            }
            .await;

            let elapsed = start.elapsed().as_secs_f64().max(0.001);
            let ev = match res {
                Ok((bytes, crc32, dest)) => {
                    let mbps = (bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                    AsyncEvent::TransferDone {
                        record: TransferRecord {
                            is_upload: false,
                            filename: remote_name.clone(),
                            bytes,
                            elapsed_secs: elapsed,
                            ok: true,
                            detail: format!("{mbps:.2} MiB/s · CRC32 {:08x}", crc32),
                        },
                        notice: (
                            format!(
                                "下载完成：{}（已保存至 {}）",
                                remote_name,
                                dest.display()
                            ),
                            false,
                        ),
                    }
                }
                Err(err) => AsyncEvent::TransferDone {
                    record: TransferRecord {
                        is_upload: false,
                        filename: remote_name.clone(),
                        bytes: 0,
                        elapsed_secs: elapsed,
                        ok: false,
                        detail: err.to_string(),
                    },
                    notice: (format!("下载 {remote_name} 失败：{err}"), true),
                },
            };
            let _ = tx.send(ev);
            repaint.request_repaint();
        });
    }

    fn trigger_push_file(&mut self, ctx: &egui::Context, local_path: PathBuf) {
        if self.transfer_busy {
            self.set_notice("当前已有文件传输任务正在进行，请稍候", true);
            return;
        }
        let target = self.active_target_str();
        if target.is_empty() {
            self.set_notice("请先指定远端节点 ID", true);
            return;
        }
        let relay = match self.effective_relay_url() {
            Ok(r) => r,
            Err(err) => {
                self.set_notice(format!("{err}"), true);
                return;
            }
        };
        let target_addr = match parse_target_auto(&target, relay.as_ref()) {
            Ok((_, addr)) => addr,
            Err(err) => {
                self.set_notice(format!("目标地址无效：{err}"), true);
                return;
            }
        };

        let filename = match local_path.file_name().and_then(|n| n.to_str()) {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => {
                self.set_notice("无效的本地文件路径", true);
                return;
            }
        };

        self.transfer_busy = true;
        self.transfer_status = format!("正在上传：{filename} ...");

        let ep = self.endpoint.clone();
        let token = self.effective_client_token();
        let tx = self.ev_tx.clone();
        let repaint = ctx.clone();

        self.rt_handle.spawn(async move {
            let start = Instant::now();
            let res: Result<(u64, u32)> = async {
                let mut file = tokio::fs::File::open(&local_path)
                    .await
                    .with_context(|| format!("无法打开本地文件 {}", local_path.display()))?;
                let meta = file.metadata().await?;
                if !meta.is_file() {
                    bail!("目标不是常规文件");
                }
                let total_size = meta.len();

                let conn = ep
                    .connect(target_addr, ALPN_FILE)
                    .await
                    .context("连接远端文件服务失败")?;
                let (mut send, mut recv) = conn.open_bi().await.context("打开文件通道失败")?;
                write_frame(
                    &mut send,
                    &FileRequest::Push {
                        filename: filename.clone(),
                        size: total_size,
                        access_token: token,
                    },
                )
                .await?;

                match read_frame::<_, FileResponse>(&mut recv).await? {
                    Some(FileResponse::Ready) => {}
                    Some(FileResponse::Error { message }) => bail!("远端拒绝上传：{message}"),
                    other => bail!("非预期响应：{other:?}"),
                }

                let mut buf = vec![0u8; FILE_CHUNK_SIZE];
                let mut hasher = Crc32::new();
                loop {
                    let n = file.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    send.write_all(&buf[..n]).await?;
                    hasher.update(&buf[..n]);
                }
                let _ = send.finish();
                let local_crc = hasher.finalize();

                let result = match read_frame::<_, FileResponse>(&mut recv).await? {
                    Some(FileResponse::Done { bytes, crc32, .. }) => {
                        if crc32 != local_crc {
                            bail!("CRC32 校验不一致");
                        }
                        Ok((bytes, crc32))
                    }
                    Some(FileResponse::Error { message }) => bail!("远端写入失败：{message}"),
                    other => bail!("非预期完成响应：{other:?}"),
                };
                conn.close(0u32.into(), b"push done");
                result
            }
            .await;

            let elapsed = start.elapsed().as_secs_f64().max(0.001);
            let ev = match res {
                Ok((bytes, crc32)) => {
                    let mbps = (bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                    AsyncEvent::TransferDone {
                        record: TransferRecord {
                            is_upload: true,
                            filename: filename.clone(),
                            bytes,
                            elapsed_secs: elapsed,
                            ok: true,
                            detail: format!("{mbps:.2} MiB/s · CRC32 {:08x}", crc32),
                        },
                        notice: (
                            format!("上传完成：{}（{}）", filename, format_bytes(bytes)),
                            false,
                        ),
                    }
                }
                Err(err) => AsyncEvent::TransferDone {
                    record: TransferRecord {
                        is_upload: true,
                        filename: filename.clone(),
                        bytes: 0,
                        elapsed_secs: elapsed,
                        ok: false,
                        detail: err.to_string(),
                    },
                    notice: (format!("上传 {filename} 失败：{err}"), true),
                },
            };
            let _ = tx.send(ev);
            repaint.request_repaint();
        });
    }

    fn drain_async_events(&mut self) {
        while let Ok(ev) = self.ev_rx.try_recv() {
            match ev {
                AsyncEvent::Probe(outcome) => self.probe = outcome,
                AsyncEvent::RemoteFiles(state) => self.remote_files = state,
                AsyncEvent::TransferDone { record, notice } => {
                    self.transfer_busy = false;
                    self.transfer_status.clear();
                    if self.transfer_history.len() >= MAX_TRANSFER_HISTORY {
                        self.transfer_history.pop_back();
                    }
                    self.transfer_history.push_front(record);
                    self.refresh_local_storage_stats();
                    self.set_notice(notice.0, notice.1);
                }
                AsyncEvent::Autostart { info, notice } => {
                    self.autostart = info;
                    self.autostart_busy = false;
                    if let Some((msg, is_err)) = notice {
                        self.set_notice(msg, is_err);
                    }
                }
                AsyncEvent::Monitors(list) => {
                    self.monitors = list;
                }
            }
        }
    }

    fn security_score(&self) -> (usize, bool, bool, bool) {
        let has_relay = !self.relay_url_str.trim().is_empty();
        let has_token =
            !self.access_token_str.trim().is_empty() || !self.host_access_token.trim().is_empty();
        let has_allowlist = !self.allow_peers.is_empty();
        let score = usize::from(has_relay) + usize::from(has_token) + usize::from(has_allowlist);
        (score, has_relay, has_token, has_allowlist)
    }

    fn apply_preset(&mut self, mw: u16, fps: u8, br: u32, view_only: bool, label: &str) {
        self.client_max_width = mw;
        self.client_fps = fps;
        self.client_bitrate_kbps = br;
        self.client_view_only = view_only;
        self.dirty = true;
        self.set_notice(format!("已切换至「{label}」画质档位"), false);
    }

    fn render_sidebar(&mut self, ctx: &egui::Context, p: UiPalette) {
        egui::SidePanel::left("meshdesk_sidebar")
            .resizable(false)
            .exact_width(236.0)
            .frame(
                egui::Frame::group(ctx.style().as_ref())
                    .fill(p.sidebar_bg)
                    .stroke(egui::Stroke::new(1.0, p.border_subtle))
                    .inner_margin(egui::Margin::symmetric(12, 16)),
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
                                    .size(19.0)
                                    .color(p.text_primary),
                            );
                            pill_badge(
                                ui,
                                concat!("v", env!("CARGO_PKG_VERSION")),
                                p.accent_soft,
                                p.accent,
                            );
                        });
                        ui.label(
                            egui::RichText::new("原生远程桌面 · 虚拟组网")
                                .color(p.text_muted)
                                .size(11.5),
                        );
                    });
                });

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(10.0);

                let nav_items = [
                    (NavTab::Overview, "◈", "概览与快捷连接"),
                    (NavTab::Devices, "❖", "设备簿与组网"),
                    (NavTab::Files, "⇄", "文件传输中心"),
                    (NavTab::Network, "◎", "网络与安全"),
                    (NavTab::Host, "▣", "本机被控服务"),
                    (NavTab::Client, "✦", "主控画面偏好"),
                    (NavTab::System, "⚙", "系统与开机自启"),
                ];

                for (tab, icon, label) in nav_items {
                    let selected = self.tab == tab;
                    if nav_item_button(ui, p, selected, icon, label).clicked() {
                        self.tab = tab;
                        if tab == NavTab::Files || tab == NavTab::System {
                            self.refresh_local_storage_stats();
                        }
                    }
                    ui.add_space(2.0);
                }

                // Bottom online status card (explicit top_down inside bottom_up so rows are never inverted)
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(2.0);
                    subtle_card_frame(ui, p).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                            ui.horizontal(|ui| {
                                pill_badge(ui, "● 被控在线", p.success_soft, p.success);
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
                                    self.devices.len()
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
                    .stroke(egui::Stroke::new(1.0, p.border_subtle))
                    .inner_margin(egui::Margin::symmetric(20, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (title, sub) = match self.tab {
                        NavTab::Overview => (
                            "概览与快捷连接",
                            "查看本机节点身份、一键连接常用设备或探测 NAT 打洞质量",
                        ),
                        NavTab::Devices => (
                            "设备簿与组网",
                            "管理常用远端设备分组、置顶收藏，支持一键远控、测速与传文件",
                        ),
                        NavTab::Files => (
                            "文件传输中心",
                            "独立 QUIC 通道双向上传/下载（64 KiB 分块 + 端到端 CRC32 校验）",
                        ),
                        NavTab::Network => (
                            "网络与安全",
                            "配置自建 Linux 中继、节点私钥与会话访问口令",
                        ),
                        NavTab::Host => (
                            "本机被控服务",
                            "管理共享屏幕、键鼠/音频/文件权限、磁盘配额与访问白名单",
                        ),
                        NavTab::Client => (
                            "主控画面偏好",
                            "配置画质预设、编码宽度、目标帧率、码率上限与截图配额",
                        ),
                        NavTab::System => (
                            "系统与开机自启",
                            "管理静默后台自启、监控磁盘配额并一键清理临时缓存",
                        ),
                    };

                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(title)
                                .strong()
                                .size(17.5)
                                .color(p.text_primary),
                        );
                        ui.label(egui::RichText::new(sub).color(p.text_muted).size(12.0));
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let save_label = if self.dirty {
                            "保存配置 •"
                        } else {
                            "保存配置"
                        };
                        if ui
                            .add_sized(
                                [96.0, 32.0],
                                egui::Button::new(
                                    egui::RichText::new(save_label)
                                        .color(egui::Color32::WHITE)
                                        .strong()
                                        .size(13.0),
                                )
                                .fill(p.accent)
                                .stroke(egui::Stroke::NONE)
                                .corner_radius(egui::CornerRadius::same(8)),
                            )
                            .clicked()
                        {
                            self.save_config();
                        }

                        if self.dirty
                            && ui
                                .add_sized([80.0, 32.0], egui::Button::new("放弃修改"))
                                .clicked()
                        {
                            let prev = self.saved_cfg.clone();
                            self.load_form_from_config(&prev);
                            self.set_notice("已恢复为上次保存的配置", false);
                        }

                        if ui
                            .add_sized(
                                [96.0, 32.0],
                                egui::Button::new(
                                    egui::RichText::new(if self.dark_mode {
                                        "☀ 浅色主题"
                                    } else {
                                        "☾ 深色主题"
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
                (p.danger_soft, p.danger, "▲")
            } else {
                (p.success_soft, p.success, "✓")
            };
            egui::TopBottomPanel::bottom("meshdesk_notice_bar")
                .frame(
                    egui::Frame::group(ctx.style().as_ref())
                        .fill(bg)
                        .stroke(egui::Stroke::new(1.0, fg))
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
        // 4 KPI summary cards
        let (sec_score, _, _, _) = self.security_score();
        let (relay_title, relay_bg, relay_fg) = if self.active_relay_url.is_some() {
            ("私有中继", p.success_soft, p.success)
        } else {
            ("公共中继", p.warning_soft, p.warning)
        };
        let mon_text = if self.monitors.is_empty() {
            "默认主屏".to_string()
        } else {
            let m = self
                .monitors
                .iter()
                .find(|m| m.is_primary)
                .unwrap_or(&self.monitors[0]);
            format!("{} 屏 · {}×{}", self.monitors.len(), m.width, m.height)
        };
        let (sec_bg, sec_fg) = if sec_score == 3 {
            (p.success_soft, p.success)
        } else {
            (p.warning_soft, p.warning)
        };
        let (auto_text, auto_bg, auto_fg) = if self.autostart.running {
            ("运行中", p.success_soft, p.success)
        } else if self.autostart.installed {
            ("已安装", p.warning_soft, p.warning)
        } else {
            ("未开启", p.accent_soft, p.accent)
        };

        ui.columns(4, |cols| {
            card_frame(&cols[0], p).show(&mut cols[0], |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("中继网络").color(p.text_muted).size(12.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        pill_badge(ui, relay_title, relay_bg, relay_fg);
                    });
                });
                ui.add_space(6.0);
                let sub = if self.active_relay_url.is_some() {
                    "已连接自建节点"
                } else {
                    "建议配置私有中继"
                };
                ui.label(egui::RichText::new(sub).strong().size(13.5));
                ui.add_space(4.0);
                if ui.small_button("网络配置 →").clicked() {
                    self.tab = NavTab::Network;
                }
            });

            card_frame(&cols[1], p).show(&mut cols[1], |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("本机显示器").color(p.text_muted).size(12.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        pill_badge(ui, "已就绪", p.accent_soft, p.accent);
                    });
                });
                ui.add_space(6.0);
                ui.label(egui::RichText::new(mon_text).strong().size(13.5));
                ui.add_space(4.0);
                if ui.small_button("被控设置 →").clicked() {
                    self.tab = NavTab::Host;
                }
            });

            card_frame(&cols[2], p).show(&mut cols[2], |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("安全加固").color(p.text_muted).size(12.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        pill_badge(ui, &format!("{sec_score}/3"), sec_bg, sec_fg);
                    });
                });
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(if sec_score == 3 {
                        "三层防护已满配"
                    } else {
                        "建议完善安全策略"
                    })
                    .strong()
                    .size(13.5),
                );
                ui.add_space(4.0);
                if ui.small_button("安全向导 →").clicked() {
                    self.tab = NavTab::Network;
                }
            });

            card_frame(&cols[3], p).show(&mut cols[3], |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("后台自启").color(p.text_muted).size(12.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        pill_badge(ui, auto_text, auto_bg, auto_fg);
                    });
                });
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!(
                        "共享已用 {}",
                        format_bytes(self.local_shared_bytes)
                    ))
                    .strong()
                    .size(13.5),
                );
                ui.add_space(4.0);
                if ui.small_button("系统与清理 →").clicked() {
                    self.tab = NavTab::System;
                }
            });
        });

        ui.add_space(12.0);

        // Quick Connect Hero Card
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("发起远程控制").strong().size(15.5));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    pill_badge(
                        ui,
                        &format!(
                            "{}px · {}帧 · {}kbps",
                            if self.client_max_width == 0 {
                                "原生".to_string()
                            } else {
                                self.client_max_width.to_string()
                            },
                            self.client_fps,
                            self.client_bitrate_kbps
                        ),
                        p.accent_soft,
                        p.accent,
                    );
                });
            });
            ui.label(
                egui::RichText::new("粘贴远端节点 ID 或完整连接凭证，按回车或点击按钮立即建立低延迟远控连接")
                    .color(p.text_muted)
                    .size(12.0),
            );
            ui.add_space(10.0);

            ui.horizontal(|ui| {
                let edit = ui.add_sized(
                    [ui.available_width() - 232.0, 34.0],
                    egui::TextEdit::singleline(&mut self.quick_target)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("输入远端节点 ID 或连接凭证..."),
                );
                let enter_pressed =
                    edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                let connect_clicked = ui
                    .add_sized(
                        [126.0, 34.0],
                        egui::Button::new(
                            egui::RichText::new("连接远端桌面")
                                .color(egui::Color32::WHITE)
                                .strong(),
                        )
                        .fill(p.success)
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(egui::CornerRadius::same(8)),
                    )
                    .clicked();

                let view_clicked = ui
                    .add_sized(
                        [90.0, 34.0],
                        egui::Button::new(egui::RichText::new("仅观看").strong())
                            .corner_radius(egui::CornerRadius::same(8)),
                    )
                    .clicked();

                if enter_pressed || connect_clicked {
                    self.launch_remote_desktop(None, false);
                } else if view_clicked {
                    self.launch_remote_desktop(None, true);
                }
            });

            ui.add_space(10.0);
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
                    self.refresh_local_storage_stats();
                    self.trigger_list_files(ctx, None);
                }
                if ui.small_button("★ 收藏到设备簿").clicked() {
                    let target = self.active_target_str();
                    if target.is_empty() {
                        self.set_notice("请先输入远端节点 ID 再收藏", true);
                    } else {
                        self.dev_form_peer_id = target;
                        if self.dev_form_name.trim().is_empty() {
                            self.dev_form_name = format!("远端设备 {}", self.devices.len() + 1);
                        }
                        self.editing_device_idx = None;
                        self.tab = NavTab::Devices;
                        self.set_notice("已带入节点 ID，请填写别名后点击保存设备", false);
                    }
                }
            });

            // Inline NAT Probe Result
            match self.probe.clone() {
                ProbeOutcome::Idle => {}
                ProbeOutcome::Loading(msg) => {
                    ui.add_space(10.0);
                    subtle_card_frame(ui, p).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(msg);
                        });
                    });
                }
                ProbeOutcome::Err(err) => {
                    ui.add_space(10.0);
                    subtle_card_frame(ui, p).show(ui, |ui| {
                        ui.colored_label(p.danger, err);
                    });
                }
                ProbeOutcome::PingOk {
                    path_kind,
                    path_detail,
                    rtt_ms,
                    host_note,
                } => {
                    ui.add_space(10.0);
                    subtle_card_frame(ui, p).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            let (bg, fg, label) = if path_kind == "DIRECT" {
                                (p.success_soft, p.success, "P2P 直连")
                            } else if path_kind == "RELAY" {
                                (p.warning_soft, p.warning, "中继转发")
                            } else {
                                (p.accent_soft, p.accent, path_kind.as_str())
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

            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(
                    "远控快捷键：右Ctrl+1..4 切屏  ·  右Ctrl+S 截图  ·  右Ctrl+V 仅观看  ·  右Ctrl+M 静音  ·  右Ctrl+R 关键帧  ·  右Ctrl+Esc 退出",
                )
                .color(p.text_muted)
                .size(11.5),
            );
        });

        // Quick-launch Pinned / Recent Devices Strip
        if !self.devices.is_empty() {
            ui.add_space(12.0);
            let mut top_indices: Vec<usize> = (0..self.devices.len()).collect();
            top_indices.sort_by(|&a, &b| {
                let da = &self.devices[a];
                let db = &self.devices[b];
                db.pinned
                    .cmp(&da.pinned)
                    .then_with(|| db.last_connected_unix.cmp(&da.last_connected_unix))
            });
            top_indices.truncate(4);

            let mut quick_action: Option<(String, bool, bool)> = None;
            card_frame(ui, p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("常用设备快捷入口").strong().size(15.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("管理全部设备 →").clicked() {
                            self.tab = NavTab::Devices;
                        }
                    });
                });
                ui.add_space(6.0);
                let count = top_indices.len();
                ui.columns(count, |cols| {
                    for (slot, &idx) in top_indices.iter().enumerate() {
                        let dev = &self.devices[idx];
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
                                            pill_badge(ui, &dev.group, p.accent_soft, p.accent);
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
                                if ui.small_button("文件").clicked() {
                                    quick_action = Some((dev.peer_id.clone(), false, true));
                                }
                            });
                        });
                    }
                });
            });

            if let Some((peer, view_only, open_files)) = quick_action {
                self.quick_target = peer.clone();
                if open_files {
                    self.tab = NavTab::Files;
                    self.refresh_local_storage_stats();
                    self.trigger_list_files(ctx, Some(&peer));
                } else {
                    self.launch_remote_desktop(Some(&peer), view_only);
                }
            }
        }

        ui.add_space(12.0);

        // Local Identity Card
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("本机节点身份（供主控端连入）").strong().size(15.0));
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
                        &format!("{} / {} 台", self.devices.len(), MAX_SAVED_DEVICES),
                        p.accent_soft,
                        p.accent,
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
        let mut groups: Vec<String> = vec!["全部".to_string(), "★ 置顶".to_string()];
        for d in &self.devices {
            if !d.group.is_empty() && !groups.iter().any(|g| g == &d.group) {
                groups.push(d.group.clone());
            }
        }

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

            let kw = self.device_search.trim().to_ascii_lowercase();
            let mut visible_indices: Vec<usize> = self
                .devices
                .iter()
                .enumerate()
                .filter(|(_, d)| {
                    let group_ok = match self.device_group_filter.as_str() {
                        "全部" => true,
                        "★ 置顶" => d.pinned,
                        other => d.group == other,
                    };
                    let kw_ok = kw.is_empty()
                        || d.name.to_ascii_lowercase().contains(&kw)
                        || d.peer_id.to_ascii_lowercase().contains(&kw)
                        || d.group.to_ascii_lowercase().contains(&kw)
                        || d.note.to_ascii_lowercase().contains(&kw);
                    group_ok && kw_ok
                })
                .map(|(i, _)| i)
                .collect();

            visible_indices.sort_by(|&a, &b| {
                let da = &self.devices[a];
                let db = &self.devices[b];
                db.pinned
                    .cmp(&da.pinned)
                    .then_with(|| db.last_connected_unix.cmp(&da.last_connected_unix))
                    .then_with(|| da.name.cmp(&db.name))
            });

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
                    let dev = &self.devices[idx];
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
                                pill_badge(ui, &dev.group, p.accent_soft, p.accent);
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
                    self.quick_target = peer.clone();
                    self.launch_remote_desktop(Some(&peer), view_only);
                }
                DeviceAction::Ping(peer) => {
                    self.quick_target = peer.clone();
                    self.tab = NavTab::Overview;
                    self.trigger_ping_probe(ctx, Some(&peer));
                }
                DeviceAction::Files(peer) => {
                    self.quick_target = peer.clone();
                    self.tab = NavTab::Files;
                    self.refresh_local_storage_stats();
                    self.trigger_list_files(ctx, Some(&peer));
                }
                DeviceAction::AllowPeer(peer) => {
                    if !self.allow_peers.iter().any(|x| x == &peer) {
                        self.allow_peers.push(peer);
                        self.save_config();
                        self.set_notice("已将该设备加入本机被控白名单并热生效", false);
                    } else {
                        self.set_notice("该设备已在本机白名单中", false);
                    }
                }
                DeviceAction::CopyId(peer) => {
                    ctx.copy_text(peer);
                    self.set_notice("已复制设备节点 ID 到剪贴板", false);
                }
                DeviceAction::TogglePin(idx) => {
                    if let Some(d) = self.devices.get_mut(idx) {
                        d.pinned = !d.pinned;
                    }
                    self.save_config();
                }
                DeviceAction::Edit(idx) => {
                    if let Some(d) = self.devices.get(idx).cloned() {
                        self.editing_device_idx = Some(idx);
                        self.dev_form_name = d.name;
                        self.dev_form_peer_id = d.peer_id;
                        self.dev_form_group = d.group;
                        self.dev_form_note = d.note;
                        self.dev_form_pinned = d.pinned;
                    }
                }
                DeviceAction::Delete(idx) => {
                    if idx < self.devices.len() {
                        let removed = self.devices.remove(idx);
                        if self.editing_device_idx == Some(idx) {
                            self.editing_device_idx = None;
                        }
                        self.save_config();
                        self.set_notice(format!("已从设备簿移除「{}」", removed.name), false);
                    }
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
                if !self.devices.is_empty() {
                    egui::ComboBox::from_id_salt("files_device_picker")
                        .selected_text("从设备簿快选...")
                        .width(170.0)
                        .show_ui(ui, |ui| {
                            for dev in &self.devices {
                                if ui
                                    .selectable_label(
                                        self.quick_target == dev.peer_id,
                                        format!("{} ({})", dev.name, short_id(&dev.peer_id)),
                                    )
                                    .clicked()
                                {
                                    self.quick_target = dev.peer_id.clone();
                                }
                            }
                        });
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("打开本机共享目录").clicked() {
                        let dir = self.resolved_transfer_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        open_in_file_manager(&dir);
                    }
                    if ui.small_button("刷新本机列表").clicked() {
                        self.refresh_local_storage_stats();
                    }
                });
            });
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.add_sized(
                    [ui.available_width() - 146.0, 30.0],
                    egui::TextEdit::singleline(&mut self.quick_target)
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

            if self.transfer_busy {
                ui.add_space(8.0);
                subtle_card_frame(ui, p).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(egui::RichText::new(&self.transfer_status).strong());
                    });
                });
            }
        });

        ui.add_space(12.0);

        let mut download_req: Option<String> = None;
        let mut upload_req: Option<PathBuf> = None;
        let shared_dir = self.resolved_transfer_dir();
        let quota_bytes = self.host_max_transfer_dir_mb.max(16) * 1024 * 1024;
        let used_ratio = (self.local_shared_bytes as f32 / quota_bytes as f32).clamp(0.0, 1.0);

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

                match self.remote_files.clone() {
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
                        ui.colored_label(p.danger, err);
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
                                                                !self.transfer_busy,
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
                            format_bytes(self.local_shared_bytes),
                            self.host_max_transfer_dir_mb
                        ))
                        .desired_height(16.0),
                );
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.add_sized(
                        [ui.available_width() - 88.0, 26.0],
                        egui::TextEdit::singleline(&mut self.custom_upload_path)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("或输入任意本地文件路径直接上传..."),
                    );
                    if ui
                        .add_enabled(!self.transfer_busy, egui::Button::new("上传文件"))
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
                        if self.local_files.is_empty() {
                            ui.label(
                                egui::RichText::new(
                                    "本机共享目录为空，可将待发送文件放入共享目录后点击上传。",
                                )
                                .color(p.text_muted),
                            );
                        } else {
                            for f in &self.local_files {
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
                                                        !self.transfer_busy,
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
                    if !self.transfer_history.is_empty() && ui.small_button("清空记录").clicked() {
                        self.transfer_history.clear();
                    }
                });
            });
            ui.add_space(6.0);
            if self.transfer_history.is_empty() {
                ui.label(egui::RichText::new("本次会话尚无文件传输记录。").color(p.text_muted));
            } else {
                for rec in &self.transfer_history {
                    ui.horizontal_wrapped(|ui| {
                        let (dir_lbl, bg, fg) = if rec.is_upload {
                            ("↑ 上传", p.accent_soft, p.accent)
                        } else {
                            ("↓ 下载", p.success_soft, p.success)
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
                            ui.colored_label(p.danger, &rec.detail);
                        }
                    });
                    ui.add_space(3.0);
                }
            }
        });
    }

    fn render_network(&mut self, ui: &mut egui::Ui, p: UiPalette) {
        let (_, has_relay, has_token, has_allowlist) = self.security_score();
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
                    egui::TextEdit::singleline(&mut self.relay_url_str)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("填写 Linux 中继管理台发布的中继地址，留空则使用公共中继"),
                )
                .changed()
            {
                self.dirty = true;
            }
            ui.add_space(10.0);

            ui.label("节点私钥路径");
            if ui
                .add_sized(
                    [ui.available_width(), 30.0],
                    egui::TextEdit::singleline(&mut self.key_path_str)
                        .font(egui::TextStyle::Monospace),
                )
                .changed()
            {
                self.dirty = true;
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
                        egui::TextEdit::singleline(&mut self.access_token_str)
                            .password(!self.show_access_token)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("留空表示不启用口令校验"),
                    )
                    .changed()
                {
                    self.dirty = true;
                }
                if ui
                    .button(if self.show_access_token { "隐藏" } else { "显示" })
                    .clicked()
                {
                    self.show_access_token = !self.show_access_token;
                }
                if ui.button("随机生成").clicked() {
                    self.access_token_str = generate_random_token(24);
                    self.show_access_token = true;
                    self.dirty = true;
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
                pill_badge(ui, "保存即热重载", p.success_soft, p.success);
            });
            ui.add_space(8.0);

            if ui
                .checkbox(&mut self.host_enabled, "主控连接时同步开启本机被控服务（双向互控）")
                .changed()
            {
                self.dirty = true;
            }
            if ui
                .checkbox(&mut self.host_allow_input, "允许远端键鼠输入控制（关闭则仅观看）")
                .changed()
            {
                self.dirty = true;
            }
            if ui
                .checkbox(&mut self.host_file_transfer, "启用独立 QUIC 文件传输服务（带 CRC32 校验）")
                .changed()
            {
                self.dirty = true;
            }
            if ui
                .checkbox(&mut self.host_clipboard, "启用双向剪贴板文本同步")
                .changed()
            {
                self.dirty = true;
            }
            if ui
                .checkbox(&mut self.host_audio, "启用实时桌面音频采集回传")
                .changed()
            {
                self.dirty = true;
            }
        });

        ui.add_space(12.0);
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("画面、共享目录配额与白名单").strong().size(15.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("刷新显示器").clicked() {
                        self.refresh_monitors_async();
                        self.set_notice("正在刷新本机显示器列表...", false);
                    }
                });
            });
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.label("默认共享显示器：");
                let selected_label = self
                    .monitors
                    .iter()
                    .find(|m| m.index == self.host_monitor)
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
                    .unwrap_or_else(|| format!("[{}] 默认显示器", self.host_monitor));

                egui::ComboBox::from_id_salt("host_monitor_combo")
                    .selected_text(selected_label)
                    .width(340.0)
                    .show_ui(ui, |ui| {
                        if self.monitors.is_empty() {
                            if ui
                                .selectable_value(&mut self.host_monitor, 0, "[0] 默认主显示器")
                                .changed()
                            {
                                self.dirty = true;
                            }
                        } else {
                            for m in &self.monitors {
                                let text = format!(
                                    "[{}] {} ({}×{}){}",
                                    m.index,
                                    m.name,
                                    m.width,
                                    m.height,
                                    if m.is_primary { " · 主屏" } else { "" }
                                );
                                if ui
                                    .selectable_value(&mut self.host_monitor, m.index, text)
                                    .changed()
                                {
                                    self.dirty = true;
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
                        egui::Slider::new(&mut self.host_bitrate_kbps, 500..=20000)
                            .suffix(" kbps"),
                    )
                    .changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(8.0);

            ui.label("文件传输共享目录");
            if ui
                .add_sized(
                    [ui.available_width(), 28.0],
                    egui::TextEdit::singleline(&mut self.host_transfer_dir)
                        .font(egui::TextStyle::Monospace),
                )
                .changed()
            {
                self.dirty = true;
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("单文件上传上限：");
                if ui
                    .add(
                        egui::DragValue::new(&mut self.host_max_upload_mb)
                            .range(1..=4096)
                            .suffix(" MiB"),
                    )
                    .changed()
                {
                    self.dirty = true;
                }
                ui.add_space(16.0);
                ui.label("共享目录磁盘配额：");
                if ui
                    .add(
                        egui::DragValue::new(&mut self.host_max_transfer_dir_mb)
                            .range(16..=16384)
                            .suffix(" MiB"),
                    )
                    .changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(8.0);

            ui.label("被控端独立访问口令覆盖（可选，留空沿用公共口令）");
            ui.horizontal(|ui| {
                if ui
                    .add_sized(
                        [ui.available_width() - 78.0, 28.0],
                        egui::TextEdit::singleline(&mut self.host_access_token)
                            .password(!self.show_host_token)
                            .font(egui::TextStyle::Monospace),
                    )
                    .changed()
                {
                    self.dirty = true;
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
                self.allow_peers.len()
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
                    let raw = self.new_allow_peer.trim().to_string();
                    for item in raw.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
                        let s = item.trim();
                        if !s.is_empty() && !self.allow_peers.iter().any(|p| p == s) {
                            self.allow_peers.push(s.to_string());
                            self.dirty = true;
                        }
                    }
                    self.new_allow_peer.clear();
                }
            });

            if self.allow_peers.is_empty() {
                ui.label(
                    egui::RichText::new("白名单为空时不限制来源节点（建议至少配置访问口令）")
                        .color(p.text_muted)
                        .size(11.5),
                );
            } else {
                ui.add_space(6.0);
                let mut remove_idx = None;
                ui.horizontal_wrapped(|ui| {
                    for (idx, peer) in self.allow_peers.iter().enumerate() {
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
                    self.allow_peers.remove(idx);
                    self.dirty = true;
                }
            }
        });
    }

    fn render_client(&mut self, ui: &mut egui::Ui, p: UiPalette) {
        // Preset cards
        ui.columns(4, |cols| {
            for (idx, (title, sub, mw, fps, br)) in [
                ("低带宽省流", "1280px · 20帧 · 1.5M", 1280u16, 20u8, 1500u32),
                ("均衡推荐", "1280px · 30帧 · 4M", 1280, 30, 4000),
                ("办公高清", "1920px · 30帧 · 8M", 1920, 30, 8000),
                ("原生高帧", "原生 · 60帧 · 16M", 0, 60, 16000),
            ]
            .into_iter()
            .enumerate()
            {
                let active = self.client_max_width == mw
                    && self.client_fps == fps
                    && self.client_bitrate_kbps == br;
                let mut frame = card_frame(&cols[idx], p);
                if active {
                    frame = frame.stroke(egui::Stroke::new(1.5, p.accent));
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
                    egui::TextEdit::singleline(&mut self.client_peer_id)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("留空则启动 MeshDesk 时默认进入桌面控制台"),
                )
                .changed()
            {
                self.dirty = true;
            }
            ui.add_space(8.0);

            ui.label("主控端独立访问口令覆盖（可选，留空沿用公共口令）");
            ui.horizontal(|ui| {
                if ui
                    .add_sized(
                        [ui.available_width() - 78.0, 28.0],
                        egui::TextEdit::singleline(&mut self.client_access_token)
                            .password(!self.show_client_token)
                            .font(egui::TextStyle::Monospace),
                    )
                    .changed()
                {
                    self.dirty = true;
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
                let width_label = match self.client_max_width {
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
                        ] {
                            if ui
                                .selectable_value(&mut self.client_max_width, val, label)
                                .changed()
                            {
                                self.dirty = true;
                            }
                        }
                    });

                ui.add_space(12.0);
                ui.label("初始远端显示器编号：");
                if ui
                    .add(egui::DragValue::new(&mut self.client_monitor).range(0..=15))
                    .changed()
                {
                    self.dirty = true;
                }

                ui.add_space(12.0);
                ui.label("截图目录磁盘配额：");
                if ui
                    .add(
                        egui::DragValue::new(&mut self.client_max_screenshots_mb)
                            .range(10..=4096)
                            .suffix(" MiB"),
                    )
                    .changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.label("目标帧率：");
                if ui
                    .add(egui::Slider::new(&mut self.client_fps, 5..=60).suffix(" 帧/秒"))
                    .changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label("初始码率上限：");
                if ui
                    .add(
                        egui::Slider::new(&mut self.client_bitrate_kbps, 500..=20000)
                            .suffix(" kbps"),
                    )
                    .changed()
                {
                    self.dirty = true;
                }
            });
            ui.add_space(10.0);

            if ui
                .checkbox(&mut self.client_view_only, "默认仅观看模式（不发送键鼠事件）")
                .changed()
            {
                self.dirty = true;
            }
            if ui
                .checkbox(&mut self.client_clipboard, "启用双向剪贴板同步")
                .changed()
            {
                self.dirty = true;
            }
            if ui
                .checkbox(&mut self.client_audio, "接收并播放远端实时音频")
                .changed()
            {
                self.dirty = true;
            }
            if ui
                .checkbox(&mut self.client_auto_reconnect, "断线自动重连")
                .changed()
            {
                self.dirty = true;
            }
        });
    }

    fn render_system(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: UiPalette) {
        // Autostart Card
        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("系统开机后台自启").strong().size(15.0));
                let (bg, fg) = if self.autostart.running {
                    (p.success_soft, p.success)
                } else if self.autostart.installed {
                    (p.warning_soft, p.warning)
                } else {
                    (p.accent_soft, p.accent)
                };
                pill_badge(ui, &self.autostart.state, bg, fg);
            });
            ui.label(
                egui::RichText::new("在图形桌面会话中静默运行后台被控服务，无窗口弹窗，异常退出自动重启")
                    .color(p.text_muted)
                    .size(12.0),
            );
            ui.add_space(6.0);
            ui.label(egui::RichText::new(&self.autostart.detail).size(12.5));
            ui.add_space(10.0);

            ui.horizontal(|ui| {
                let can_install = self.autostart.supported && !self.autostart_busy;
                let can_uninstall =
                    self.autostart.supported && self.autostart.installed && !self.autostart_busy;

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
                    self.trigger_autostart_install();
                }
                if ui
                    .add_enabled(can_uninstall, egui::Button::new("停止并卸载后台自启"))
                    .clicked()
                {
                    self.trigger_autostart_uninstall();
                }
                if ui.button("刷新状态").clicked() {
                    self.refresh_autostart_async();
                }
            });
        });

        ui.add_space(12.0);

        // Storage & Resource Governance Card
        let shared_quota = self.host_max_transfer_dir_mb.max(16) * 1024 * 1024;
        let shared_ratio = (self.local_shared_bytes as f32 / shared_quota as f32).clamp(0.0, 1.0);
        let shots_quota = self.client_max_screenshots_mb.max(10) * 1024 * 1024;
        let shots_ratio = (self.screenshots_bytes as f32 / shots_quota as f32).clamp(0.0, 1.0);

        card_frame(ui, p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("本机磁盘配额与资源治理").strong().size(15.0));
                pill_badge(ui, "低占用模式已启用", p.success_soft, p.success);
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
                        let d = self.resolved_screenshots_dir();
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
                        format_bytes(self.local_shared_bytes),
                        self.host_max_transfer_dir_mb
                    ))
                    .size(12.5),
                );
                cols[0].add(egui::ProgressBar::new(shared_ratio).desired_height(14.0));

                cols[1].label(
                    egui::RichText::new(format!(
                        "本地截图目录：{} / {} MiB",
                        format_bytes(self.screenshots_bytes),
                        self.client_max_screenshots_mb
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
            .stroke(egui::Stroke::new(1.0, p.danger))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("危险操作 · 一键卸载并完全清理")
                            .strong()
                            .size(15.0)
                            .color(p.danger),
                    );
                    pill_badge(ui, "不可撤销", p.danger_soft, p.danger);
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
                        .stroke(egui::Stroke::new(1.0, p.danger))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                egui::RichText::new("请再次确认：以下内容将被永久删除且无法恢复")
                                    .color(p.danger)
                                    .strong()
                                    .size(13.0),
                            );
                            ui.add_space(4.0);
                            for item in describe_uninstall_targets(Some(&self.config_path)) {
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
                            std::fs::read_to_string(&self.config_path).unwrap_or_else(|_| {
                                toml::to_string_pretty(&self.saved_cfg).unwrap_or_default()
                            }),
                            65536,
                        );
                    }
                });
            });
            ui.label(
                egui::RichText::new(self.config_path.display().to_string())
                    .monospace()
                    .color(p.text_muted)
                    .size(11.5),
            );
            ui.add_space(8.0);
            egui::Frame::group(ui.style())
                .fill(p.code_bg)
                .stroke(egui::Stroke::new(1.0, p.border))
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

        let palette = UiPalette::for_mode(self.dark_mode);
        self.render_sidebar(ctx, palette);
        self.render_topbar(ctx, palette);
        self.render_notice_bar(ctx, palette);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::group(ctx.style().as_ref())
                    .fill(palette.canvas_bg)
                    .stroke(egui::Stroke::NONE)
                    .inner_margin(egui::Margin::symmetric(18, 12)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    match self.tab {
                        NavTab::Overview => self.render_overview(ui, ctx, palette),
                        NavTab::Devices => self.render_devices(ui, ctx, palette),
                        NavTab::Files => self.render_files(ui, ctx, palette),
                        NavTab::Network => self.render_network(ui, palette),
                        NavTab::Host => self.render_host(ui, palette),
                        NavTab::Client => self.render_client(ui, palette),
                        NavTab::System => self.render_system(ui, ctx, palette),
                    }
                    ui.add_space(16.0);
                });
            });
    }
}

fn parse_target_auto(
    raw_target: &str,
    relay_url: Option<&RelayUrl>,
) -> Result<(bool, iroh::EndpointAddr)> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        bail!("请先填写远端节点 ID 或连接凭证");
    }
    if let Ok(addr) = resolve_target_addr(Some(trimmed), None, relay_url) {
        return Ok((true, addr));
    }
    let addr = resolve_target_addr(None, Some(trimmed), relay_url)?;
    Ok((false, addr))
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

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.2} GiB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.2} MiB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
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
