use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, RwLock, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use meshdesk_media::capture::ScreenCapturer;
use meshdesk_proto::{
    ALPN, ALPN_FILE, ControlMessage, FileRequest, FileResponse, read_frame, write_frame,
};
use meshdesk_transport::{
    config::{
        AppConfig, DEFAULT_MAX_TRANSFER_DIR_MB, DEFAULT_MAX_UPLOAD_FILE_MB, save_app_config,
    },
    format_ticket,
    path::inspect_active_path,
    resolve_target_addr,
};
use eframe::egui;
use iroh::{Endpoint, RelayUrl};
use tokio::runtime::Handle;
use tracing::{info, warn};

use crate::autostart::{
    AutostartStatusInfo, install_autostart, query_autostart_status, uninstall_autostart,
};
use crate::host_service::HostRuntimeConfig;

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
    Network,
    Host,
    Client,
    System,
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
struct RemoteFileRow {
    name: String,
    size: u64,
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
    FilesOk {
        dir: String,
        files: Vec<RemoteFileRow>,
    },
    Err(String),
}

enum AsyncEvent {
    Probe(ProbeOutcome),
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
            .with_inner_size([1040.0, 700.0])
            .with_min_inner_size([800.0, 540.0])
            .with_title("MeshDesk · 远程桌面客户端"),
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

fn configure_theme(ctx: &egui::Context, dark: bool) {
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    if dark {
        visuals.panel_fill = egui::Color32::from_rgb(13, 18, 28);
        visuals.window_fill = egui::Color32::from_rgb(17, 24, 39);
        visuals.extreme_bg_color = egui::Color32::from_rgb(9, 13, 22);
        visuals.selection.bg_fill = egui::Color32::from_rgb(37, 99, 235);
    } else {
        visuals.panel_fill = egui::Color32::from_rgb(244, 247, 251);
        visuals.window_fill = egui::Color32::WHITE;
    }
    ctx.set_visuals(visuals);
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
    file_filter: String,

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

    // System info
    monitors: Vec<MonitorItem>,
    autostart: AutostartStatusInfo,
    autostart_busy: bool,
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

        let mut toml_preview = std::fs::read_to_string(&init.config_path)
            .unwrap_or_else(|_| toml::to_string_pretty(&init.app_cfg).unwrap_or_default());
        if toml_preview.len() > 65536 {
            toml_preview.truncate(65536);
        }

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
            file_filter: String::new(),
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
            monitors: Vec::new(),
            autostart: AutostartStatusInfo {
                supported: true,
                installed: false,
                running: false,
                state: "检测中...".to_string(),
                detail: String::new(),
            },
            autostart_busy: false,
            toml_preview,
            ev_tx,
            ev_rx,
        };

        app.load_form_from_config(&init.app_cfg);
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
        cfg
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
        self.toml_preview = rendered;
        self.dirty = false;

        if relay_changed || key_changed {
            self.set_notice(
                "配置已保存（被控参数已热生效；中继地址或私钥路径变更将在重启 MeshDesk 后生效）",
                false,
            );
        } else {
            self.set_notice("配置已保存至 meshdesk.toml，被控端参数已即时热重载！", false);
        }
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

    fn launch_remote_desktop(&mut self) {
        let target = {
            let q = self.quick_target.trim();
            if !q.is_empty() {
                q.to_string()
            } else {
                self.client_peer_id.trim().to_string()
            }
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
        if self.client_view_only {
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
                self.set_notice(format!("已拉起远控桌面窗口（进程号：{pid}）"), false);
            }
            Err(err) => {
                self.set_notice(format!("启动远控窗口失败：{err}"), true);
            }
        }
    }

    fn trigger_ping_probe(&mut self, ctx: &egui::Context) {
        let target = {
            let q = self.quick_target.trim();
            if !q.is_empty() {
                q.to_string()
            } else {
                self.client_peer_id.trim().to_string()
            }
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

    fn trigger_list_files(&mut self, ctx: &egui::Context) {
        let target = {
            let q = self.quick_target.trim();
            if !q.is_empty() {
                q.to_string()
            } else {
                self.client_peer_id.trim().to_string()
            }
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

        self.probe = ProbeOutcome::Loading("正在读取远端共享目录文件列表...".to_string());
        self.file_filter.clear();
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
                    Some(FileResponse::ListResult { dir, files }) => Ok(ProbeOutcome::FilesOk {
                        dir,
                        files: files
                            .into_iter()
                            .map(|f| RemoteFileRow {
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

            let outcome = match res {
                Ok(Ok(ok)) => ok,
                Ok(Err(err)) => ProbeOutcome::Err(format!("读取失败：{err}")),
                Err(_) => ProbeOutcome::Err("读取远端文件列表超时".to_string()),
            };
            let _ = tx.send(AsyncEvent::Probe(outcome));
            repaint.request_repaint();
        });
    }

    fn drain_async_events(&mut self) {
        while let Ok(ev) = self.ev_rx.try_recv() {
            match ev {
                AsyncEvent::Probe(outcome) => self.probe = outcome,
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

    fn render_sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("meshdesk_sidebar")
            .resizable(false)
            .exact_width(214.0)
            .show(ctx, |ui| {
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    ui.heading(egui::RichText::new("MeshDesk").strong().size(22.0));
                    ui.label(
                        egui::RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .weak()
                            .size(12.0),
                    );
                });
                ui.label(
                    egui::RichText::new("  原生 C/S 远程桌面客户端")
                        .weak()
                        .size(11.5),
                );
                ui.add_space(12.0);
                ui.separator();
                ui.add_space(8.0);

                let items = [
                    (NavTab::Overview, "概览与快捷连接"),
                    (NavTab::Network, "网络与安全"),
                    (NavTab::Host, "本机被控服务"),
                    (NavTab::Client, "主控画面偏好"),
                    (NavTab::System, "开机自启与配置"),
                ];
                for (tab, label) in items {
                    let selected = self.tab == tab;
                    let btn = egui::Button::new(egui::RichText::new(label).size(14.0))
                        .selected(selected)
                        .min_size(egui::vec2(ui.available_width(), 34.0));
                    if ui.add(btn).clicked() {
                        self.tab = tab;
                    }
                    ui.add_space(3.0);
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(8.0);
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.colored_label(
                                egui::Color32::from_rgb(16, 185, 129),
                                "● 被控服务在线",
                            );
                        });
                        let os_name = match std::env::consts::OS {
                            "macos" => "macOS",
                            "windows" => "Windows",
                            "linux" => "Linux",
                            other => other,
                        };
                        ui.label(
                            egui::RichText::new(format!("{os_name} · {}", std::env::consts::ARCH))
                                .weak()
                                .size(11.5),
                        );
                        ui.label(
                            egui::RichText::new(self.config_path.display().to_string())
                                .monospace()
                                .weak()
                                .size(10.5),
                        );
                    });
                });
            });
    }

    fn render_topbar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("meshdesk_topbar").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let (title, sub) = match self.tab {
                    NavTab::Overview => (
                        "概览与快捷连接",
                        "查看本机固定身份、拉起远控窗口或探测 NAT 打洞延迟",
                    ),
                    NavTab::Network => (
                        "网络与安全",
                        "配置 Linux 私有中继地址、持久化私钥与会话访问口令",
                    ),
                    NavTab::Host => (
                        "本机被控服务",
                        "管理共享屏幕、键鼠/文件/音频权限与白名单（保存即时热重载）",
                    ),
                    NavTab::Client => (
                        "主控画面偏好",
                        "配置默认目标、编码宽度、帧率、码率与剪贴板/音频选项",
                    ),
                    NavTab::System => (
                        "开机自启与配置",
                        "管理系统开机后台静默被控与查看 meshdesk.toml 持久化配置",
                    ),
                };

                ui.vertical(|ui| {
                    ui.label(egui::RichText::new(title).strong().size(16.0));
                    ui.label(egui::RichText::new(sub).weak().size(12.0));
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new(if self.dirty {
                                    "保存配置 *"
                                } else {
                                    "保存配置"
                                })
                                .strong(),
                            )
                            .fill(egui::Color32::from_rgb(37, 99, 235)),
                        )
                        .clicked()
                    {
                        self.save_config();
                    }

                    if self.dirty && ui.button("放弃修改").clicked() {
                        let prev = self.saved_cfg.clone();
                        self.load_form_from_config(&prev);
                        self.set_notice("已恢复为上次保存的配置", false);
                    }

                    if ui
                        .button(if self.dark_mode { "浅色" } else { "深色" })
                        .clicked()
                    {
                        self.dark_mode = !self.dark_mode;
                        configure_theme(ctx, self.dark_mode);
                    }
                });
            });
            ui.add_space(6.0);
        });
    }

    fn render_notice_bar(&mut self, ctx: &egui::Context) {
        let should_clear = self
            .notice
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() > Duration::from_secs(6));
        if should_clear {
            self.notice = None;
        }
        if let Some((msg, is_err, _)) = self.notice.clone() {
            egui::TopBottomPanel::bottom("meshdesk_notice_bar").show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let color = if is_err {
                        egui::Color32::from_rgb(248, 113, 113)
                    } else {
                        egui::Color32::from_rgb(52, 211, 153)
                    };
                    ui.colored_label(color, if is_err { "▲" } else { "✓" });
                    ui.label(msg);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("关闭").clicked() {
                            self.notice = None;
                        }
                    });
                });
                ui.add_space(4.0);
            });
        }
    }

    fn render_overview(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // 4 KPI summary cards
        let (sec_score, _, _, _) = self.security_score();
        let relay_title = if self.active_relay_url.is_some() {
            "私有中继"
        } else {
            "公共中继"
        };
        let mon_text = if self.monitors.is_empty() {
            "默认主屏".to_string()
        } else {
            let p = self
                .monitors
                .iter()
                .find(|m| m.is_primary)
                .unwrap_or(&self.monitors[0]);
            format!("{} 块屏 ({}×{})", self.monitors.len(), p.width, p.height)
        };
        let auto_text = if self.autostart.running {
            "运行中"
        } else if self.autostart.installed {
            "已安装"
        } else {
            "未开启"
        };

        ui.columns(4, |cols| {
            egui::Frame::group(cols[0].style()).show(&mut cols[0], |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("中继网络").weak().size(12.0));
                ui.label(egui::RichText::new(relay_title).strong().size(15.0));
                if ui.small_button("配置中继 →").clicked() {
                    self.tab = NavTab::Network;
                }
            });
            egui::Frame::group(cols[1].style()).show(&mut cols[1], |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("本机显示器").weak().size(12.0));
                ui.label(egui::RichText::new(mon_text).strong().size(15.0));
                if ui.small_button("被控设置 →").clicked() {
                    self.tab = NavTab::Host;
                }
            });
            egui::Frame::group(cols[2].style()).show(&mut cols[2], |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("安全防护").weak().size(12.0));
                ui.label(
                    egui::RichText::new(format!("{sec_score} / 3 项已加固"))
                        .strong()
                        .size(15.0),
                );
                if ui.small_button("安全加固 →").clicked() {
                    self.tab = NavTab::Network;
                }
            });
            egui::Frame::group(cols[3].style()).show(&mut cols[3], |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("开机后台自启").weak().size(12.0));
                ui.label(egui::RichText::new(auto_text).strong().size(15.0));
                if ui.small_button("自启管理 →").clicked() {
                    self.tab = NavTab::System;
                }
            });
        });

        ui.add_space(12.0);

        // Quick Connect Card
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new("发起远程控制").strong().size(15.0));
            ui.label(
                egui::RichText::new("输入远端节点 ID 或完整连接凭证，立即拉起低延迟独立远控桌面窗口")
                    .weak()
                    .size(12.5),
            );
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                let edit = ui.add_sized(
                    [ui.available_width() - 124.0, 30.0],
                    egui::TextEdit::singleline(&mut self.quick_target)
                        .font(egui::TextStyle::Monospace)
                        .hint_text("粘贴远端节点 ID 或连接凭证，按回车键直接连接"),
                );
                let enter_pressed =
                    edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                let connect_clicked = ui
                    .add_sized(
                        [114.0, 30.0],
                        egui::Button::new(egui::RichText::new("连接远端桌面").strong())
                            .fill(egui::Color32::from_rgb(16, 185, 129)),
                    )
                    .clicked();

                if enter_pressed || connect_clicked {
                    self.launch_remote_desktop();
                }
            });

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("快捷画质：").weak().size(12.5));
                if ui.small_button("流畅 720p · 30帧").clicked() {
                    self.apply_preset(1280, 30, 4000, false, "流畅 720p");
                }
                if ui.small_button("高清 1080p · 30帧").clicked() {
                    self.apply_preset(1920, 30, 8000, false, "高清 1080p");
                }
                if ui.small_button("超清 2K · 60帧").clicked() {
                    self.apply_preset(2560, 60, 16000, false, "超清 2K");
                }
                if ui.small_button("仅观看模式").clicked() {
                    self.apply_preset(1280, 30, 4000, true, "仅观看模式");
                }
            });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("探测 NAT 与延迟").clicked() {
                    self.trigger_ping_probe(ctx);
                }
                if ui.button("浏览远端共享文件").clicked() {
                    self.trigger_list_files(ctx);
                }
            });

            // Probe Result Panel
            match self.probe.clone() {
                ProbeOutcome::Idle => {}
                ProbeOutcome::Loading(msg) => {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(msg);
                    });
                }
                ProbeOutcome::Err(err) => {
                    ui.add_space(8.0);
                    ui.colored_label(egui::Color32::from_rgb(248, 113, 113), err);
                }
                ProbeOutcome::PingOk {
                    path_kind,
                    path_detail,
                    rtt_ms,
                    host_note,
                } => {
                    ui.add_space(8.0);
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        let (color, kind_zh) = if path_kind == "DIRECT" {
                            (egui::Color32::from_rgb(52, 211, 153), "直连 (DIRECT)")
                        } else if path_kind == "RELAY" {
                            (egui::Color32::from_rgb(251, 191, 36), "中继 (RELAY)")
                        } else {
                            (egui::Color32::from_rgb(148, 163, 184), path_kind.as_str())
                        };
                        ui.colored_label(color, egui::RichText::new(kind_zh).strong());
                        ui.label(egui::RichText::new(format!("往返延迟：{rtt_ms:.2} 毫秒")).strong());
                        ui.label(egui::RichText::new(path_detail).monospace().weak());
                    });
                    if !host_note.is_empty() {
                        ui.label(egui::RichText::new(host_note).monospace().weak().size(12.0));
                    }
                }
                ProbeOutcome::FilesOk { dir, files } => {
                    ui.add_space(8.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label(format!("远端目录：{dir}（共 {} 个文件）", files.len()));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_sized(
                                [180.0, 22.0],
                                egui::TextEdit::singleline(&mut self.file_filter)
                                    .hint_text("筛选文件名..."),
                            );
                        });
                    });
                    let kw = self.file_filter.trim().to_ascii_lowercase();
                    egui::Grid::new("remote_files_grid")
                        .striped(true)
                        .num_columns(2)
                        .min_col_width(140.0)
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new("文件名").strong());
                            ui.label(egui::RichText::new("大小").strong());
                            ui.end_row();
                            for f in files.iter().filter(|f| {
                                kw.is_empty() || f.name.to_ascii_lowercase().contains(&kw)
                            }) {
                                ui.label(egui::RichText::new(&f.name).monospace());
                                ui.label(format_bytes(f.size));
                                ui.end_row();
                            }
                        });
                }
            }

            ui.add_space(8.0);
            ui.separator();
            ui.label(
                egui::RichText::new(
                    "远控窗口快捷键：右Ctrl+1..4 切屏  |  右Ctrl+S 截图  |  右Ctrl+V 仅观看  |  右Ctrl+M 静音  |  右Ctrl+R 关键帧  |  右Ctrl+Esc 退出",
                )
                .weak()
                .size(11.5),
            );
        });

        ui.add_space(12.0);

        // Local Identity Card
        egui::Frame::group(ui.style()).show(ui, |ui| {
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
            ui.label(
                egui::RichText::new(&self.endpoint_id)
                    .monospace()
                    .size(13.0),
            );
            ui.add_space(4.0);
            ui.checkbox(&mut self.show_ticket, "展开查看完整连接凭证");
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

    fn render_network(&mut self, ui: &mut egui::Ui) {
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
                egui::Frame::group(cols[idx].style()).show(&mut cols[idx], |ui| {
                    ui.set_width(ui.available_width());
                    let color = if ok {
                        egui::Color32::from_rgb(52, 211, 153)
                    } else {
                        egui::Color32::from_rgb(251, 191, 36)
                    };
                    ui.horizontal(|ui| {
                        ui.colored_label(color, "●");
                        ui.label(egui::RichText::new(title).strong());
                    });
                    ui.label(egui::RichText::new(desc).weak().size(12.0));
                });
            }
        });

        ui.add_space(12.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new("公共网络与身份配置").strong().size(15.0));
            ui.label(
                egui::RichText::new("修改中继地址或私钥路径后，保存并重启 MeshDesk 生效")
                    .weak()
                    .size(12.0),
            );
            ui.add_space(10.0);

            ui.label("自建中继地址");
            if ui
                .add_sized(
                    [ui.available_width(), 28.0],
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
                    [ui.available_width(), 28.0],
                    egui::TextEdit::singleline(&mut self.key_path_str)
                        .font(egui::TextStyle::Monospace),
                )
                .changed()
            {
                self.dirty = true;
            }
            ui.label(
                egui::RichText::new("相对路径自动保存在系统标准应用数据目录内")
                    .weak()
                    .size(11.5),
            );
            ui.add_space(10.0);

            ui.label("全局会话访问口令");
            ui.horizontal(|ui| {
                if ui
                    .add_sized(
                        [ui.available_width() - 160.0, 28.0],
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

    fn render_host(&mut self, ui: &mut egui::Ui) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new("被控服务能力开关（保存即热重载）").strong().size(15.0));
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
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("画面、共享目录与白名单").strong().size(15.0));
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
                        [ui.available_width() - 70.0, 28.0],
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
                    [ui.available_width() - 80.0, 28.0],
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
                        .weak()
                        .size(11.5),
                );
            } else {
                ui.add_space(6.0);
                let mut remove_idx = None;
                ui.horizontal_wrapped(|ui| {
                    for (idx, peer) in self.allow_peers.iter().enumerate() {
                        egui::Frame::group(ui.style()).show(ui, |ui| {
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

    fn render_client(&mut self, ui: &mut egui::Ui) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(egui::RichText::new("主控连接与画质预设").strong().size(15.0));
            ui.add_space(6.0);

            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("一键预设：").weak());
                if ui.small_button("低带宽省流 (1280/20帧)").clicked() {
                    self.apply_preset(1280, 20, 1500, false, "低带宽省流");
                }
                if ui.small_button("均衡推荐 (1280/30帧)").clicked() {
                    self.apply_preset(1280, 30, 4000, false, "均衡推荐");
                }
                if ui.small_button("办公高清 (1920/30帧)").clicked() {
                    self.apply_preset(1920, 30, 8000, false, "办公高清");
                }
                if ui.small_button("原生高帧 (原生/60帧)").clicked() {
                    self.apply_preset(0, 60, 16000, false, "原生高帧");
                }
            });
            ui.add_space(10.0);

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
                        [ui.available_width() - 70.0, 28.0],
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

            ui.horizontal(|ui| {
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

                ui.add_space(16.0);
                ui.label("初始远端显示器编号：");
                if ui
                    .add(egui::DragValue::new(&mut self.client_monitor).range(0..=15))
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

    fn render_system(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("系统开机后台自启").strong().size(15.0));
                let badge_color = if self.autostart.running {
                    egui::Color32::from_rgb(52, 211, 153)
                } else if self.autostart.installed {
                    egui::Color32::from_rgb(251, 191, 36)
                } else {
                    egui::Color32::GRAY
                };
                ui.colored_label(badge_color, format!("[{}]", self.autostart.state));
            });
            ui.label(
                egui::RichText::new("在图形桌面会话中静默运行后台被控服务，无窗口弹窗，异常退出自动重启")
                    .weak()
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
                    .add_enabled(can_install, egui::Button::new("开启并立即启动后台自启"))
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
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("配置文件预览 (meshdesk.toml)").strong().size(15.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("复制配置").clicked() {
                        ctx.copy_text(self.toml_preview.clone());
                        self.set_notice("已复制 meshdesk.toml 配置内容到剪贴板", false);
                    }
                    if ui.small_button("重新读取").clicked() {
                        self.toml_preview = std::fs::read_to_string(&self.config_path)
                            .unwrap_or_else(|_| {
                                toml::to_string_pretty(&self.saved_cfg).unwrap_or_default()
                            });
                    }
                });
            });
            ui.label(
                egui::RichText::new(self.config_path.display().to_string())
                    .monospace()
                    .weak()
                    .size(11.5),
            );
            ui.add_space(6.0);
            let mut ro = self.toml_preview.clone();
            ui.add_sized(
                [ui.available_width(), 280.0],
                egui::TextEdit::multiline(&mut ro)
                    .font(egui::TextStyle::Monospace)
                    .interactive(false),
            );
        });
    }
}

impl eframe::App for MeshDeskApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_async_events();

        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::S)) {
            self.save_config();
        }

        self.render_sidebar(ctx);
        self.render_topbar(ctx);
        self.render_notice_bar(ctx);

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(4.0);
                match self.tab {
                    NavTab::Overview => self.render_overview(ui, ctx),
                    NavTab::Network => self.render_network(ui),
                    NavTab::Host => self.render_host(ui),
                    NavTab::Client => self.render_client(ui),
                    NavTab::System => self.render_system(ui, ctx),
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
