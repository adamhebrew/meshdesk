//! MeshDesk 单窗口多标签应用壳层（严格事件驱动，零无条件轮询重绘）。

pub mod shell;
mod shell_files;
mod shell_host;
mod shell_views;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use anyhow::Result;
use eframe::egui;
use iroh::{Endpoint, RelayUrl};
use meshdesk_transport::{config::AppConfig, format_ticket};
use tokio::runtime::Handle;
use tracing::{info, warn};

use crate::console_state::ConsoleState;
use crate::host_service::{HostRuntimeConfig, HostUiBridge};

use self::shell::MeshDeskShell;

/// 单窗口多标签原生桌面客户端启动上下文。
pub struct DesktopUiInit {
    pub rt_handle: Handle,
    pub endpoint: Endpoint,
    pub host_cfg: Arc<RwLock<HostRuntimeConfig>>,
    pub host_bridge: Option<HostUiBridge>,
    pub app_cfg: AppConfig,
    pub config_path: PathBuf,
    pub active_relay_url: Option<RelayUrl>,
    pub active_relay_ca_cert: Option<PathBuf>,
    pub active_key_path: PathBuf,
    /// 可选：启动后立即在单窗口内打开的远控标签（目标 PeerId/Ticket, view_only）。
    pub initial_session: Option<(String, bool)>,
}

/// 以 RustDesk 风格单窗口多标签壳层启动 MeshDesk 主界面。
pub fn run_single_window_shell(init: DesktopUiInit) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1240.0, 800.0])
            .with_min_inner_size([920.0, 620.0])
            .with_title("MeshDesk · 跨平台远程桌面与虚拟组网"),
        ..Default::default()
    };

    eframe::run_native(
        "MeshDesk",
        options,
        Box::new(move |cc| {
            load_system_cjk_font(&cc.egui_ctx);
            cc.egui_ctx.set_theme(egui::ThemePreference::Dark);

            let local_peer_id = init.endpoint.id().to_string();
            let local_ticket = format_ticket(&init.endpoint).to_string();
            let mut console = ConsoleState::new(
                init.app_cfg,
                init.host_cfg,
                init.config_path,
                init.active_relay_url,
                init.active_relay_ca_cert,
                init.active_key_path,
            );
            console.refresh_local_storage_stats();

            let mut app = MeshDeskShell::new(
                cc,
                local_peer_id,
                local_ticket,
                console,
                init.endpoint,
                init.rt_handle,
                init.host_bridge,
            );
            if let Some((target, view_only)) = init.initial_session {
                app.open_initial_session(target, view_only);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|err| anyhow::anyhow!("启动单窗口多标签壳层失败: {err}"))
}

fn load_system_cjk_font(ctx: &egui::Context) {
    let candidates: &[&str] = if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
        ]
    } else if cfg!(target_os = "windows") {
        &[r"C:\Windows\Fonts\msyh.ttc", r"C:\Windows\Fonts\simhei.ttf"]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        ]
    };

    for raw in candidates {
        let path = PathBuf::from(raw);
        if let Ok(bytes) = std::fs::read(&path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "os_cjk".to_owned(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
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
            info!(font = %path.display(), "loaded system CJK font for single-window shell");
            return;
        }
    }
    warn!("no system CJK font found for single-window shell");
}
