#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod autostart;
mod client_app;
mod desktop_ui;
mod host_service;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use meshdesk_media::capture::ScreenCapturer;
use meshdesk_proto::{ALPN, ALPN_AUDIO, ALPN_FILE};
use meshdesk_transport::{
    TransportConfig, bind_endpoint,
    config::{
        DEFAULT_MAX_LOG_FILE_BYTES, DEFAULT_MAX_SCREENSHOTS_MB, DEFAULT_MAX_TRANSFER_DIR_MB,
        DEFAULT_MAX_UPLOAD_FILE_MB, cleanup_stale_part_files, default_data_dir, load_app_config,
        prune_dir_to_budget, resolve_config_path, resolve_data_path, truncate_oversized_logs,
    },
    identity::parse_endpoint_id,
};
use iroh::RelayUrl;
use tracing::info;

use crate::client_app::{
    ClientRuntimeConfig, run_diagnostic_mode, run_file_transfer_mode, run_remote_desktop_gui,
};
use crate::desktop_ui::{DesktopUiInit, run_desktop_console};
use crate::host_service::{HostRuntimeConfig, print_host_banner, spawn_host_router};

/// meshdesk 统一原生 C/S 远控应用（Windows / macOS Apple Silicon）
/// 同一个桌面程序可同时作为被控端与主控端运行（纯原生 C/S 架构，不依赖浏览器）：
/// - 默认双击启动（未指定远端目标）：开启【本机被控服务 + 原生桌面控制面板】；
/// - 传 --host-only 时：以静默无界面被控守护模式运行（适合开机后台自启）；
/// - 传入 --peer-id / --ticket（或在 meshdesk.toml 中配置）时：直接拉起远控桌面窗口（默认同时开启本机被控服务，传 --no-host 可仅作主控）。
#[derive(Debug, Parser)]
#[command(name = "meshdesk", version)]
struct Args {
    /// 可选配置文件路径（不传时默认读写系统应用数据目录中的 meshdesk.toml）
    #[arg(long)]
    config: Option<PathBuf>,

    /// 仅作为无界面后台被控端运行（即使 meshdesk.toml 中配置了 client.peer_id 也不打开任何窗口，适合开机后台自启）
    #[arg(long, default_value_t = false, conflicts_with = "no_host")]
    host_only: bool,

    /// 仅作为主控端运行（连接远端时不对外暴露本机桌面/文件/音频服务）
    #[arg(long, default_value_t = false, conflicts_with = "host_only")]
    no_host: bool,

    /// 安装并启动本机开机后台自启（以 --host-only 在交互式桌面会话静默运行）
    #[arg(long, default_value_t = false, conflicts_with_all = ["uninstall_autostart", "autostart_status"])]
    install_autostart: bool,

    /// 停止并卸载本机开机后台自启
    #[arg(long, default_value_t = false, conflicts_with_all = ["install_autostart", "autostart_status"])]
    uninstall_autostart: bool,

    /// 查看本机开机后台自启的安装与运行状态
    #[arg(long, default_value_t = false, conflicts_with_all = ["install_autostart", "uninstall_autostart"])]
    autostart_status: bool,

    /// 一键彻底卸载并清理本机所有 MeshDesk 服务、配置、私钥、共享文件、日志与程序本体
    #[arg(long, default_value_t = false)]
    uninstall_all: bool,

    /// 列出本机所有显示器编号与分辨率后退出
    #[arg(long, default_value_t = false)]
    list_monitors: bool,

    /// 自建 iroh-relay URL（同时作用于本机被控服务与主控连接）
    #[arg(long, env = "MESHDESK_RELAY_URL")]
    relay_url: Option<RelayUrl>,

    /// 节点持久化私钥路径（固定本机唯一 EndpointId，默认 meshdesk.key）
    #[arg(long, env = "MESHDESK_KEY_PATH")]
    key_path: Option<PathBuf>,

    /// 会话访问口令（本机被控校验与连接远端校验共用）
    #[arg(long, env = "MESHDESK_ACCESS_TOKEN")]
    access_token: Option<String>,

    /// 即使指定了自定义 relay，也同时开启 n0 公共发现服务
    #[arg(long, default_value_t = false)]
    enable_n0_discovery: bool,

    // ================= 被控端选项 =================
    /// 允许接入本机被控服务的客户端 EndpointId 白名单（可重复传入）
    #[arg(long = "allow-peer")]
    allow_peers: Vec<String>,

    /// 本机文件传输共享目录（默认 meshdesk-shared，所有上传/下载严格限制在该目录内）
    #[arg(long, env = "MESHDESK_TRANSFER_DIR")]
    transfer_dir: Option<PathBuf>,

    /// 禁用本机被控端文件传输服务
    #[arg(long, default_value_t = false)]
    no_file_transfer: bool,

    /// 本机被控端仅观看模式：禁止远端键鼠输入注入
    #[arg(long, default_value_t = false)]
    no_input: bool,

    // ================= 主控端选项 =================
    /// 远端节点的完整 Ticket（与 --peer-id 二选一）
    #[arg(long, conflicts_with = "peer_id")]
    ticket: Option<String>,

    /// 远端节点的固定 EndpointId（配合 --relay-url 使用）
    #[arg(long, env = "MESHDESK_PEER_ID", conflicts_with = "ticket")]
    peer_id: Option<String>,

    /// 上传本地文件到远端共享目录（独立 QUIC 通道，不打开桌面窗口）
    #[arg(long, value_name = "LOCAL_PATH", conflicts_with_all = ["pull_file", "list_remote_files"])]
    send_file: Option<PathBuf>,

    /// 配合 --send-file 指定保存到远端的文件名（默认沿用本地文件名）
    #[arg(long, value_name = "REMOTE_NAME")]
    remote_name: Option<String>,

    /// 从远端共享目录下载指定文件（独立 QUIC 通道，不打开桌面窗口）
    #[arg(long, value_name = "REMOTE_NAME", conflicts_with_all = ["send_file", "list_remote_files"])]
    pull_file: Option<String>,

    /// 配合 --pull-file 指定本地保存路径（默认保存到当前目录同名文件）
    #[arg(long, value_name = "LOCAL_PATH")]
    out: Option<PathBuf>,

    /// 列出远端共享目录中的所有可下载文件
    #[arg(long, default_value_t = false, conflicts_with_all = ["send_file", "pull_file"])]
    list_remote_files: bool,

    /// 远控画面最大编码宽度（默认 1280，传 0 使用远端原生分辨率）
    #[arg(long)]
    max_width: Option<u16>,

    /// 目标帧率（1..=60）
    #[arg(long)]
    fps: Option<u8>,

    /// 初始码率上限（kbps）
    #[arg(long)]
    bitrate_kbps: Option<u32>,

    /// 目标显示器编号（0 为主屏）
    #[arg(long)]
    monitor: Option<usize>,

    /// 主控端仅观看模式（不发送键鼠事件；运行中可按 右Ctrl+V 切换）
    #[arg(long, default_value_t = false)]
    view_only: bool,

    /// 禁用双向剪贴板同步
    #[arg(long, default_value_t = false)]
    no_clipboard: bool,

    /// 禁用实时音频采集与播放（主控端运行中可按 右Ctrl+M 静音）
    #[arg(long, default_value_t = false)]
    no_audio: bool,

    /// 禁用主控端断线自动重连
    #[arg(long, default_value_t = false)]
    no_reconnect: bool,

    /// 仅执行连通性与打洞延迟探测（不打开画面窗口）
    #[arg(long, default_value_t = false)]
    ping_only: bool,

    /// Ping 探测次数（0 表示持续运行；仅在 --ping-only 模式下生效）
    #[arg(long, default_value_t = 10)]
    count: u64,

    /// Ping 间隔（毫秒；仅在 --ping-only 模式下生效）
    #[arg(long, default_value_t = 1000)]
    interval_ms: u64,

    /// 进入交互式文本 Echo 诊断模式（不打开画面窗口）
    #[arg(long, default_value_t = false)]
    interactive: bool,
}

/// 构造受严格资源约束的 Tokio 运行时：限制工作线程数（1~2）、阻塞线程池上限（4）与线程栈大小（1 MiB），
/// 防止在多核主机上空闲时占用过多内存与线程资源。
fn build_bounded_runtime(workers: usize) -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers.clamp(1, 2))
        .max_blocking_threads(4)
        .thread_stack_size(1024 * 1024)
        .enable_all()
        .build()
        .map_err(Into::into)
}

/// 启动时自动执行磁盘配额清理：清理过期分片、按配额裁剪截图目录、截断超限后台日志。
fn run_startup_disk_hygiene(transfer_dir: &Path, max_screenshots_mb: u64) {
    cleanup_stale_part_files(transfer_dir, Duration::from_secs(3600));
    let shots_dir = default_data_dir().join("screenshots");
    prune_dir_to_budget(
        &shots_dir,
        ".bmp",
        max_screenshots_mb.max(10) * 1024 * 1024,
        30,
    );
    truncate_oversized_logs(&default_data_dir().join("logs"), DEFAULT_MAX_LOG_FILE_BYTES);
    #[cfg(target_os = "macos")]
    if let Ok(home) = std::env::var("HOME") {
        let mac_logs = PathBuf::from(home)
            .join("Library")
            .join("Logs")
            .join("meshdesk");
        truncate_oversized_logs(&mac_logs, DEFAULT_MAX_LOG_FILE_BYTES);
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "meshdesk=info,meshdesk_transport=info,meshdesk_media=info".into()),
        )
        .init();

    let args = Args::parse();

    if args.install_autostart {
        return autostart::install_autostart(args.config.as_ref());
    }
    if args.uninstall_autostart {
        return autostart::uninstall_autostart();
    }
    if args.autostart_status {
        return autostart::autostart_status();
    }
    if args.uninstall_all {
        autostart::uninstall_and_clean_all(args.config.as_deref())?;
        return Ok(());
    }

    if args.list_monitors {
        let monitors = ScreenCapturer::list_monitors()?;
        for m in monitors {
            println!(
                "[{}] {} ({}x{}){}",
                m.index,
                m.name,
                m.width,
                m.height,
                if m.is_primary { " [PRIMARY]" } else { "" }
            );
        }
        return Ok(());
    }

    let _ = std::fs::create_dir_all(default_data_dir());
    let config_path = resolve_config_path(args.config.as_deref());
    let file_cfg = load_app_config(args.config.as_deref())?;
    let initial_app_cfg = file_cfg.clone();
    let hp = file_cfg.host;
    let cp = file_cfg.client;

    let relay_url: Option<RelayUrl> = match args.relay_url {
        Some(url) => Some(url),
        None => match file_cfg.relay_url.or(hp.relay_url).or(cp.relay_url) {
            Some(raw) => Some(raw.parse()?),
            None => None,
        },
    };

    let key_path = resolve_data_path(
        args.key_path
            .or(file_cfg.key_path)
            .or(hp.key_path)
            .or(cp.key_path)
            .as_deref()
            .unwrap_or_else(|| Path::new("meshdesk.key")),
    );

    let host_token = args
        .access_token
        .clone()
        .or(hp.access_token)
        .or(file_cfg.access_token.clone())
        .filter(|s| !s.is_empty());
    let client_token = args
        .access_token
        .or(cp.access_token)
        .or(file_cfg.access_token)
        .filter(|s| !s.is_empty());

    let mut allow_peers = HashSet::new();
    for raw in hp.allow_peers.iter().chain(args.allow_peers.iter()) {
        allow_peers.insert(parse_endpoint_id(raw)?);
    }

    let transfer_dir_path = resolve_data_path(
        args.transfer_dir
            .or(hp.transfer_dir)
            .as_deref()
            .unwrap_or_else(|| Path::new("meshdesk-shared")),
    );
    let max_screenshots_mb = cp
        .max_screenshots_mb
        .unwrap_or(DEFAULT_MAX_SCREENSHOTS_MB)
        .clamp(10, 2048);
    run_startup_disk_hygiene(&transfer_dir_path, max_screenshots_mb);

    let host_cfg = HostRuntimeConfig {
        allow_peers: Arc::new(allow_peers),
        access_token: host_token.map(Arc::new),
        transfer_dir: Arc::new(transfer_dir_path),
        enable_file_transfer: !args.no_file_transfer && hp.file_transfer.unwrap_or(true),
        max_upload_file_mb: hp
            .max_upload_file_mb
            .unwrap_or(DEFAULT_MAX_UPLOAD_FILE_MB)
            .clamp(1, 4096),
        max_transfer_dir_mb: hp
            .max_transfer_dir_mb
            .unwrap_or(DEFAULT_MAX_TRANSFER_DIR_MB)
            .clamp(16, 16384),
        allow_input: !args.no_input && hp.allow_input.unwrap_or(true),
        enable_clipboard: !args.no_clipboard && hp.clipboard.unwrap_or(true),
        enable_audio: !args.no_audio && hp.audio.unwrap_or(true),
        default_monitor: args.monitor.or(hp.monitor).unwrap_or(0),
        default_bitrate_kbps: args.bitrate_kbps.or(hp.bitrate_kbps).unwrap_or(4000),
    };

    let peer_id = args.peer_id.or(cp.peer_id);
    let client_cfg = ClientRuntimeConfig {
        ticket: args.ticket,
        peer_id,
        relay_url: relay_url.clone(),
        key_path: key_path.clone(),
        access_token: client_token,
        enable_n0_discovery: args.enable_n0_discovery,
        send_file: args.send_file,
        remote_name: args.remote_name,
        pull_file: args.pull_file,
        out: args.out,
        list_remote_files: args.list_remote_files,
        max_width: args.max_width.or(cp.max_width).unwrap_or(1280),
        fps: args.fps.or(cp.fps).unwrap_or(30).clamp(5, 60),
        bitrate_kbps: args.bitrate_kbps.or(cp.bitrate_kbps).unwrap_or(4000),
        monitor: args.monitor.or(cp.monitor).unwrap_or(0),
        view_only: args.view_only || cp.view_only.unwrap_or(false),
        enable_clipboard: !args.no_clipboard && cp.clipboard.unwrap_or(true),
        enable_audio: !args.no_audio && cp.audio.unwrap_or(true),
        auto_reconnect: !args.no_reconnect && cp.auto_reconnect.unwrap_or(true),
        max_screenshots_mb,
        count: args.count,
        interval_ms: args.interval_ms,
        interactive: args.interactive,
    };

    // 1) 单次文件传输工具模式
    if client_cfg.send_file.is_some()
        || client_cfg.pull_file.is_some()
        || client_cfg.list_remote_files
    {
        let rt = build_bounded_runtime(1)?;
        return rt.block_on(run_file_transfer_mode(client_cfg));
    }

    // 2) 单次网络诊断模式
    if args.ping_only || client_cfg.interactive {
        let rt = build_bounded_runtime(1)?;
        return rt.block_on(run_diagnostic_mode(client_cfg));
    }

    // 3) 静默无界面后台被控守护模式（--host-only，用于系统开机后台自启）
    if args.host_only {
        let rt = build_bounded_runtime(2)?;
        return rt.block_on(async move {
            let transport_cfg = TransportConfig {
                key_path: Some(key_path),
                relay_url: relay_url.clone(),
                enable_n0_discovery: args.enable_n0_discovery,
                alpns: vec![ALPN.to_vec(), ALPN_FILE.to_vec(), ALPN_AUDIO.to_vec()],
            };
            let endpoint = bind_endpoint(&transport_cfg).await?;
            endpoint.online().await;

            let shared_host_cfg = Arc::new(RwLock::new(host_cfg.clone()));
            print_host_banner(&endpoint, relay_url.as_ref(), &host_cfg, "HOST-DAEMON");
            let router = spawn_host_router(endpoint, shared_host_cfg);

            tokio::signal::ctrl_c().await?;
            info!("shutting down meshdesk host daemon...");
            router.shutdown().await?;
            Ok(())
        });
    }

    // 4) 默认原生 C/S 桌面客户端模式（未指定远端目标时：同时运行本机被控服务 + 原生桌面控制台）
    let has_remote_target = client_cfg.ticket.is_some() || client_cfg.peer_id.is_some();
    if !has_remote_target {
        let rt = build_bounded_runtime(2)?;

        let (endpoint, router, shared_host_cfg) = rt.block_on(async {
            let transport_cfg = TransportConfig {
                key_path: Some(key_path.clone()),
                relay_url: relay_url.clone(),
                enable_n0_discovery: args.enable_n0_discovery,
                alpns: vec![ALPN.to_vec(), ALPN_FILE.to_vec(), ALPN_AUDIO.to_vec()],
            };
            let endpoint = bind_endpoint(&transport_cfg).await?;
            endpoint.online().await;
            let shared_host_cfg = Arc::new(RwLock::new(host_cfg.clone()));
            print_host_banner(&endpoint, relay_url.as_ref(), &host_cfg, "HOST+GUI");
            let router = spawn_host_router(endpoint.clone(), Arc::clone(&shared_host_cfg));
            anyhow::Ok((endpoint, router, shared_host_cfg))
        })?;

        let ui_res = run_desktop_console(DesktopUiInit {
            rt_handle: rt.handle().clone(),
            endpoint,
            host_cfg: shared_host_cfg,
            app_cfg: initial_app_cfg,
            config_path,
            explicit_config: args.config,
            active_relay_url: relay_url,
            active_key_path: key_path,
        });

        info!("desktop console closed; shutting down local host service...");
        let _ = rt.block_on(router.shutdown());
        return ui_res;
    }

    // 5) 直接远控桌面窗口模式（传入 --peer-id / --ticket 或配置了 client.peer_id）
    let enable_local_host = !args.no_host && hp.enabled.unwrap_or(true);
    run_remote_desktop_gui(client_cfg, enable_local_host.then_some(host_cfg))
}
