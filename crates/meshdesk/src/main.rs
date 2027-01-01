#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod app;
#[allow(dead_code)]
mod autostart;
mod cli_modes;
#[allow(dead_code)]
mod console_state;
#[allow(dead_code)]
mod console_tasks;
mod host_service;
#[allow(dead_code)]
mod remote_client;
#[allow(dead_code)]
mod render;
#[allow(dead_code)]
mod runtime_config;
#[allow(dead_code)]
mod session;
#[allow(dead_code)]
mod state;
#[allow(dead_code)]
mod ui;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use iroh::RelayUrl;
use meshdesk_media::capture::ScreenCapturer;
use meshdesk_proto::host_alpns;
use meshdesk_transport::{
    TransportConfig, bind_endpoint,
    config::{
        default_data_dir, ensure_default_host_access_token, load_app_config, resolve_config_path,
    },
    storage::{HygieneMode, StorageGovernance},
};
use tracing::{info, warn};

use crate::app::{DesktopUiInit, run_single_window_shell};
use crate::cli_modes::{run_check_relay_from_config, run_diagnostic_mode, run_file_transfer_mode};
use crate::host_service::{HostUiBridge, print_host_banner, spawn_host_router, spawn_host_router_with_bridge};
use crate::runtime_config::{CliOverrides, resolve_runtime};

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

    /// 内部参数：以 Windows SCM LocalSystem 服务模式运行（Session 0 Broker）
    #[arg(long, default_value_t = false, hide = true)]
    windows_service: bool,

    /// 内部参数：由 Session 0 Broker 拉起的活动控制台会话代理模式
    #[arg(long, default_value_t = false, hide = true)]
    session_agent: bool,

    /// 列出本机所有显示器编号与分辨率后退出
    #[arg(long, default_value_t = false)]
    list_monitors: bool,

    /// 自建 iroh-relay URL（同时作用于本机被控服务与主控连接）
    #[arg(long, env = "MESHDESK_RELAY_URL")]
    relay_url: Option<RelayUrl>,

    /// 可选：私有中继自建根 CA 证书路径（PEM 格式 .crt/.pem，用于无域名裸 IP 私有 CA 场景）
    #[arg(long, env = "MESHDESK_RELAY_CA_CERT")]
    relay_ca_cert: Option<PathBuf>,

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

    /// 检测中继服务器 WebSocket `/relay` 连通性与握手延迟后退出（不依赖 `/ping` 或 `/generate_204`）
    #[arg(long, default_value_t = false)]
    check_relay: bool,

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

fn main() -> Result<()> {
    // Windows 下尽早声明 Per-Monitor DPI Aware v2，统一采图与输入注入坐标系
    meshdesk_media::power::init_process_dpi_awareness();

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "meshdesk=info,meshdesk_transport=info,meshdesk_media=info".into());
    if let Some(log_file) = std::env::var_os("MESHDESK_LOG_FILE")
        .filter(|p| !p.is_empty())
        .and_then(|p| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
        })
    {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(log_file))
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .init();
    }

    let args = Args::parse();


    if args.windows_service {
        return autostart::run_windows_service_broker(args.config.as_deref());
    }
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

    let data_dir = default_data_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    // 启动期崩溃自愈：若上次被控进程异常退出残留了 display_restore.json，立即还原原始系统分辨率
    meshdesk_media::display_mode::recover_stale_display_mode(&data_dir);
    let config_path = resolve_config_path(args.config.as_deref());
    let mut file_cfg = load_app_config(args.config.as_deref())?;
    if args.check_relay {
        let rt = build_bounded_runtime(1)?;
        return rt.block_on(run_check_relay_from_config(args.relay_url, args.relay_ca_cert, &file_cfg));
    }

    let is_one_shot_cli = args.list_remote_files
        || args.send_file.is_some()
        || args.pull_file.is_some()
        || args.ping_only
        || args.interactive;
    let host_will_run = !args.no_host && !is_one_shot_cli && file_cfg.host.enabled.unwrap_or(true);
    let cli_has_auth = args.access_token.as_deref().is_some_and(|s| !s.trim().is_empty())
        || args.allow_peers.iter().any(|p| !p.trim().is_empty());
    if host_will_run && !cli_has_auth {
        match ensure_default_host_access_token(&mut file_cfg, &config_path) {
            Ok(Some(_)) => {
                info!(path = %config_path.display(), "generated default high-entropy host access token");
            }
            Ok(None) => {}
            Err(err) => {
                warn!(%err, "failed to persist auto-generated default host access token");
            }
        }
    }
    let cli_overrides = CliOverrides {
        relay_url: args.relay_url,
        relay_ca_cert: args.relay_ca_cert,
        key_path: args.key_path,
        access_token: args.access_token,
        enable_n0_discovery: args.enable_n0_discovery,
        allow_peers: args.allow_peers,
        transfer_dir: args.transfer_dir,
        no_file_transfer: args.no_file_transfer,
        no_input: args.no_input,
        no_clipboard: args.no_clipboard,
        no_audio: args.no_audio,
        no_host: args.no_host,
        ticket: args.ticket,
        peer_id: args.peer_id,
        send_file: args.send_file,
        remote_name: args.remote_name,
        pull_file: args.pull_file,
        out: args.out,
        list_remote_files: args.list_remote_files,
        max_width: args.max_width,
        fps: args.fps,
        bitrate_kbps: args.bitrate_kbps,
        monitor: args.monitor,
        view_only: args.view_only,
        no_reconnect: args.no_reconnect,
        ping_only: args.ping_only,
        count: args.count,
        interval_ms: args.interval_ms,
        interactive: args.interactive,
    };
    let resolved = resolve_runtime(&file_cfg, &cli_overrides)?;
    StorageGovernance::new(resolved.storage_policy).run_hygiene(HygieneMode::Startup);

    // 1) 单次文件传输工具模式
    if let Some(job) = resolved.file_transfer {
        let rt = build_bounded_runtime(1)?;
        return rt.block_on(run_file_transfer_mode(job));
    }

    // 2) 单次网络诊断模式
    if let Some(job) = resolved.diagnostic {
        let rt = build_bounded_runtime(1)?;
        return rt.block_on(run_diagnostic_mode(job));
    }

    // 3) 静默无界面后台被控守护模式（--host-only / --session-agent，用于系统开机后台自启与控制台会话代理）
    if args.host_only || args.session_agent {
        let rt = build_bounded_runtime(2)?;
        let key_path = resolved.key_path;
        let relay_url = resolved.relay_url;
        let relay_ca_cert = resolved.relay_ca_cert;
        let host_cfg = resolved.host;
        let enable_n0 = args.enable_n0_discovery;
        return rt.block_on(async move {
            let transport_cfg = TransportConfig {
                key_path: Some(key_path),
                relay_url: relay_url.clone(),
                relay_ca_cert,
                enable_n0_discovery: enable_n0,
                alpns: host_alpns(),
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

    // 4) 统一单窗口多标签原生 C/S 桌面客户端（共享唯一 Tokio 运行时与 iroh::Endpoint）
    let rt = build_bounded_runtime(2)?;
    let key_path = resolved.key_path;
    let relay_url = resolved.relay_url;
    let relay_ca_cert = resolved.relay_ca_cert;
    let host_cfg = resolved.host;
    let host_enabled = resolved.host_enabled;
    let enable_n0 = args.enable_n0_discovery;
    let initial_session = resolved
        .session
        .ticket
        .or(resolved.session.peer_id)
        .map(|target| (target, resolved.session.view_only));

    let host_bridge = host_enabled.then(HostUiBridge::new);
    let (endpoint, router, shared_host_cfg) = rt.block_on(async {
        let alpns = if host_enabled { host_alpns() } else { vec![] };
        let transport_cfg = TransportConfig {
            key_path: Some(key_path.clone()), relay_url: relay_url.clone(),
            relay_ca_cert: relay_ca_cert.clone(), enable_n0_discovery: enable_n0, alpns,
        };
        let endpoint = bind_endpoint(&transport_cfg).await?;
        if tokio::time::timeout(Duration::from_secs(6), endpoint.online()).await.is_err() {
            warn!("endpoint.online() timed out after 6s; opening desktop shell anyway");
        }
        let shared_host_cfg = Arc::new(RwLock::new(host_cfg.clone()));
        let router = if host_enabled {
            print_host_banner(&endpoint, relay_url.as_ref(), &host_cfg, "HOST+GUI");
            Some(spawn_host_router_with_bridge(endpoint.clone(), Arc::clone(&shared_host_cfg), host_bridge.clone()))
        } else { None };
        anyhow::Ok((endpoint, router, shared_host_cfg))
    })?;

    let ui_res = run_single_window_shell(DesktopUiInit {
        rt_handle: rt.handle().clone(),
        endpoint,
        host_cfg: shared_host_cfg,
        host_bridge,
        app_cfg: file_cfg,
        config_path,
        active_relay_url: relay_url,
        active_relay_ca_cert: relay_ca_cert,
        active_key_path: key_path,
        initial_session,
    });

    if let Some(router) = router {
        info!("desktop shell closed; shutting down local host service...");
        let _ = rt.block_on(router.shutdown());
    }
    ui_res
}

#[cfg(test)]
mod doc_contract_tests {
    use std::path::Path;

    use clap::CommandFactory;

    use super::Args;

    #[test]
    fn usage_doc_cli_table_documents_all_public_flags_and_env_vars() {
        let usage = include_str!("../../../docs/USAGE.md");
        let cli_section = usage
            .split("## 配置文件与命令行参数")
            .nth(1)
            .and_then(|rest| rest.split("## 桌面端资源占用硬限制").next())
            .expect("docs/USAGE.md 缺少 `## 配置文件与命令行参数` 章节");

        let cmd = Args::command();
        let mut missing_flags = Vec::new();
        let mut missing_envs = Vec::new();

        for arg in cmd.get_arguments() {
            if arg.is_hide_set() {
                continue;
            }
            if let Some(long) = arg.get_long() {
                if matches!(long, "help" | "version") {
                    continue;
                }
                let flag = format!("--{long}");
                if !cli_section.contains(&flag) {
                    missing_flags.push(flag);
                }
            }
            if let Some(env_name) = arg.get_env() {
                let env_str = env_name.to_string_lossy();
                if env_str.starts_with("MESHDESK_") && !cli_section.contains(env_str.as_ref()) {
                    missing_envs.push(env_str.into_owned());
                }
            }
        }

        assert!(
            missing_flags.is_empty(),
            "公开 CLI 参数未同步写入 docs/USAGE.md 参数总表: {missing_flags:?}"
        );
        assert!(
            missing_envs.is_empty(),
            "公开 CLI 环境变量未同步写入 docs/USAGE.md 参数总表: {missing_envs:?}"
        );
    }

    #[test]
    fn example_toml_parses_and_documents_devices_and_keystore() {
        let raw = include_str!("../../../meshdesk.toml.example");
        let parsed: Result<meshdesk_transport::config::AppConfig, _> = toml::from_str(raw);
        assert!(
            parsed.is_ok(),
            "meshdesk.toml.example 无法按当前 AppConfig 反序列化: {parsed:?}"
        );
        assert!(
            raw.contains("[[devices]]"),
            "meshdesk.toml.example 缺少 [[devices]] 设备簿配置示例"
        );
        assert!(
            raw.contains("__KEYSTORE__"),
            "meshdesk.toml.example 缺少系统密钥库 __KEYSTORE__ 托管说明"
        );
    }

    #[test]
    fn readme_indexes_all_adrs_and_core_docs_without_stale_terms() {
        let readme = include_str!("../../../README.md");
        let adr_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/adr");
        let mut missing = Vec::new();

        for entry in std::fs::read_dir(&adr_dir).expect("read docs/adr") {
            let entry = entry.expect("read adr dir entry");
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".md") && !readme.contains(&name) {
                missing.push(name);
            }
        }

        assert!(
            missing.is_empty(),
            "docs/adr 下存在未在 README.md 中索引的 ADR: {missing:?}"
        );
        for required in [
            "docs/USAGE.md",
            "docs/RELAY_DEPLOYMENT.md",
            "docs/DOCS_POLICY.md",
            "GLOSSARY.md",
            "/sync-media/v2",
        ] {
            assert!(
                readme.contains(required),
                "README.md 缺少必需索引或协议声明: {required}"
            );
        }
        for stale in [
            "admin_server.py",
            "admin_ui",
            "B/S",
            "connect_diag.rs",
            "softbuffer",
            "winit",
            "releases/download/v0.1.0/",
        ] {
            assert!(
                !readme.contains(stale),
                "README.md 仍残留已废弃/过时术语: {stale}"
            );
        }
    }

    #[test]
    fn usage_doc_documents_cross_platform_hotkeys() {
        let usage = include_str!("../../../docs/USAGE.md");
        assert!(
            usage.contains("右 Option") || usage.contains("右Option"),
            "docs/USAGE.md 缺少 macOS 热键修饰符（右 Option）说明"
        );
        assert!(
            usage.contains("右 Ctrl") || usage.contains("右Ctrl"),
            "docs/USAGE.md 缺少 Windows/Linux 热键修饰符（右 Ctrl）说明"
        );
        assert!(
            usage.contains("+ K"),
            "docs/USAGE.md 缺少 K 键位切换（智能键位/直通键位）快捷键说明"
        );
        assert!(
            usage.contains("+ W"),
            "docs/USAGE.md 缺少 W 唤醒被控端/强制重连快捷键说明"
        );
    }
}
