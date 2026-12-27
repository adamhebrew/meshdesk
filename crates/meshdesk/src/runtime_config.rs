use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use iroh::RelayUrl;
use meshdesk_transport::{
    config::{
        AppConfig, DEFAULT_MAX_SCREENSHOTS_MB, DEFAULT_MAX_TRANSFER_DIR_MB,
        DEFAULT_MAX_UPLOAD_FILE_MB, resolve_data_path,
    },
    identity::parse_endpoint_id,
    resolve_target_addr,
    storage::StoragePolicy,
};
use serde::{Deserialize, Serialize};

use crate::host_service::HostRuntimeConfig;

/// 默认节点持久化私钥文件名。
pub const DEFAULT_KEY_FILE: &str = "meshdesk.key";
/// 默认本机文件传输共享目录名。
pub const DEFAULT_TRANSFER_DIR: &str = "meshdesk-shared";
/// 默认远控画面最大编码宽度（0 表示不限，原生直出最高 4K/Retina）。
pub const DEFAULT_MAX_WIDTH: u16 = 0;
/// 默认目标帧率。
pub const DEFAULT_FPS: u8 = 30;
/// 默认初始码率上限（kbps，运行时随分辨率与 BPP 动态联动）。
pub const DEFAULT_BITRATE_KBPS: u32 = 8000;
/// 默认显示器编号。
pub const DEFAULT_MONITOR: usize = 0;

pub const MIN_UPLOAD_FILE_MB: u64 = 1;
pub const MAX_UPLOAD_FILE_MB: u64 = 4096;
pub const MIN_TRANSFER_DIR_MB: u64 = 16;
pub const MAX_TRANSFER_DIR_MB: u64 = 16384;
pub const MIN_SCREENSHOTS_MB: u64 = 10;
pub const MAX_SCREENSHOTS_MB: u64 = 4096;
pub const MIN_FPS: u8 = 5;
pub const MAX_FPS: u8 = 60;

pub fn clamp_upload_file_mb(mb: u64) -> u64 {
    mb.clamp(MIN_UPLOAD_FILE_MB, MAX_UPLOAD_FILE_MB)
}

pub fn clamp_transfer_dir_mb(mb: u64) -> u64 {
    mb.clamp(MIN_TRANSFER_DIR_MB, MAX_TRANSFER_DIR_MB)
}

pub fn clamp_screenshots_mb(mb: u64) -> u64 {
    mb.clamp(MIN_SCREENSHOTS_MB, MAX_SCREENSHOTS_MB)
}

pub fn clamp_fps(fps: u8) -> u8 {
    fps.clamp(MIN_FPS, MAX_FPS)
}

fn default_true() -> bool {
    true
}

fn default_scale_filter() -> String {
    "auto".to_string()
}

/// 解析用户手动指定的远端分辨率字符串（如 `"1920x1080"` / `"2560×1440"`），无效或 `"auto"` 返回 `None`。
pub fn parse_resolution_preset(raw: &str) -> Option<(u16, u16)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    let normalized = trimmed.replace(['×', 'X'], "x");
    let (w_str, h_str) = normalized.split_once('x')?;
    let w: u16 = w_str.trim().parse().ok()?;
    let h: u16 = h_str.trim().parse().ok()?;
    if (640..=7680).contains(&w) && (360..=4320).contains(&h) {
        Some((w, h))
    } else {
        None
    }
}

fn normalize_scale_filter(raw: Option<&str>) -> String {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("nearest") => "nearest".to_string(),
        Some("bilinear") => "bilinear".to_string(),
        _ => "auto".to_string(),
    }
}

/// CLI 覆盖参数（由 `main.rs::Args` 映射而来，不含一次性系统动作标志）。
#[derive(Debug, Default, Clone)]
pub struct CliOverrides {
    pub relay_url: Option<RelayUrl>,
    pub key_path: Option<PathBuf>,
    pub access_token: Option<String>,
    pub enable_n0_discovery: bool,
    pub allow_peers: Vec<String>,
    pub transfer_dir: Option<PathBuf>,
    pub no_file_transfer: bool,
    pub no_input: bool,
    pub no_clipboard: bool,
    pub no_audio: bool,
    pub no_host: bool,
    pub ticket: Option<String>,
    pub peer_id: Option<String>,
    pub send_file: Option<PathBuf>,
    pub remote_name: Option<String>,
    pub pull_file: Option<String>,
    pub out: Option<PathBuf>,
    pub list_remote_files: bool,
    pub max_width: Option<u16>,
    pub fps: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    pub monitor: Option<usize>,
    pub view_only: bool,
    pub no_reconnect: bool,
    pub ping_only: bool,
    pub count: u64,
    pub interval_ms: u64,
    pub interactive: bool,
}

/// 远控桌面会话的强类型启动规格（支持 JSON 往返并通过子进程 `stdin` 传递，避免 CLI 字符串拼接与口令暴露）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSessionSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub key_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default)]
    pub enable_n0_discovery: bool,
    pub max_width: u16,
    pub fps: u8,
    pub bitrate_kbps: u32,
    pub monitor: usize,
    #[serde(default)]
    pub view_only: bool,
    pub enable_clipboard: bool,
    pub enable_audio: bool,
    pub auto_reconnect: bool,
    pub max_screenshots_mb: u64,
    #[serde(default = "default_true")]
    pub auto_aspect_snap: bool,
    #[serde(default = "default_scale_filter")]
    pub scale_filter: String,
    #[serde(default)]
    pub match_host_display_mode: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_remote_resolution: Option<String>,
}

impl RemoteSessionSpec {
    pub fn has_target(&self) -> bool {
        self.ticket.is_some() || self.peer_id.is_some()
    }

    pub fn parsed_relay_url(&self) -> Result<Option<RelayUrl>> {
        match self
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Ok(Some(raw.parse::<RelayUrl>().context("中继地址格式无效")?)),
            None => Ok(None),
        }
    }

    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string(self).context("failed to serialize RemoteSessionSpec")
    }

    pub fn from_json(raw: &str) -> Result<Self> {
        let mut spec: Self =
            serde_json::from_str(raw).context("failed to parse RemoteSessionSpec JSON")?;
        spec.fps = clamp_fps(spec.fps);
        spec.max_screenshots_mb = clamp_screenshots_mb(spec.max_screenshots_mb);
        let _ = spec.parsed_relay_url()?;
        Ok(spec)
    }

    /// 从当前进程标准输入读取序列化的 `RemoteSessionSpec`。
    pub fn read_from_stdin() -> Result<Self> {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("failed to read RemoteSessionSpec from stdin")?;
        Self::from_json(&buf)
    }

    /// 拉起独立远控桌面子进程（满足 macOS/Windows 原生窗口事件循环独占主线程要求），
    /// 通过 `stdin` 管道传递强类型 JSON，并捕获 `stderr` 以便桌面控制台回显结构化连接失败原因。
    pub fn spawn_child_window(&self) -> Result<std::process::Child> {
        let exe = std::env::current_exe().context("无法定位 meshdesk 可执行文件")?;
        let payload = self.to_json()?;

        let mut child = Command::new(exe)
            .arg("--session-stdin")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("启动远控窗口进程失败")?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(payload.as_bytes())
                .context("写入远控会话参数失败")?;
            stdin.flush().context("刷新远控会话参数失败")?;
        }
        Ok(child)
    }
}

/// 单次文件传输 CLI 任务规格。
#[derive(Debug, Clone)]
pub struct FileTransferJob {
    pub ticket: Option<String>,
    pub peer_id: Option<String>,
    pub relay_url: Option<RelayUrl>,
    pub key_path: PathBuf,
    pub access_token: Option<String>,
    pub enable_n0_discovery: bool,
    pub action: FileTransferAction,
}

#[derive(Debug, Clone)]
pub enum FileTransferAction {
    List,
    Push {
        local_path: PathBuf,
        remote_name: Option<String>,
    },
    Pull {
        remote_name: String,
        out: Option<PathBuf>,
    },
}

/// 单次网络连通性与打洞诊断任务规格。
#[derive(Debug, Clone)]
pub struct DiagnosticJob {
    pub ticket: Option<String>,
    pub peer_id: Option<String>,
    pub relay_url: Option<RelayUrl>,
    pub key_path: PathBuf,
    pub access_token: Option<String>,
    pub enable_n0_discovery: bool,
    pub mode: DiagnosticMode,
}

#[derive(Debug, Clone)]
pub enum DiagnosticMode {
    Ping { count: u64, interval_ms: u64 },
    Interactive,
}

/// 统一配置解析后的运行时上下文。
#[derive(Debug, Clone)]
pub struct ResolvedRuntime {
    pub relay_url: Option<RelayUrl>,
    pub key_path: PathBuf,
    pub host_enabled: bool,
    pub host: HostRuntimeConfig,
    pub session: RemoteSessionSpec,
    pub file_transfer: Option<FileTransferJob>,
    pub diagnostic: Option<DiagnosticJob>,
    pub storage_policy: StoragePolicy,
}

fn non_empty_trimmed(opt: Option<&str>) -> Option<String> {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn resolve_relay_url(app: &AppConfig, cli_relay: Option<&RelayUrl>) -> Result<Option<RelayUrl>> {
    if let Some(url) = cli_relay {
        return Ok(Some(url.clone()));
    }
    let raw = non_empty_trimmed(app.relay_url.as_deref())
        .or_else(|| non_empty_trimmed(app.host.relay_url.as_deref()))
        .or_else(|| non_empty_trimmed(app.client.relay_url.as_deref()));
    match raw {
        Some(s) => Ok(Some(s.parse::<RelayUrl>().context("中继地址格式无效")?)),
        None => Ok(None),
    }
}

fn resolve_key_path(app: &AppConfig, cli_key: Option<&Path>) -> PathBuf {
    let raw = cli_key
        .or(app.key_path.as_deref())
        .or(app.host.key_path.as_deref())
        .or(app.client.key_path.as_deref())
        .unwrap_or_else(|| Path::new(DEFAULT_KEY_FILE));
    resolve_data_path(raw)
}

fn resolve_host_token(app: &AppConfig, cli_token: Option<&str>) -> Option<String> {
    non_empty_trimmed(cli_token)
        .or_else(|| non_empty_trimmed(app.host.access_token.as_deref()))
        .or_else(|| non_empty_trimmed(app.access_token.as_deref()))
}

fn resolve_client_token(app: &AppConfig, cli_token: Option<&str>) -> Option<String> {
    non_empty_trimmed(cli_token)
        .or_else(|| non_empty_trimmed(app.client.access_token.as_deref()))
        .or_else(|| non_empty_trimmed(app.access_token.as_deref()))
}

/// 统一构造 `HostRuntimeConfig`（供 `main.rs` 启动与 `desktop_ui.rs` 保存热重载共同复用）。
pub fn resolve_host_config(app: &AppConfig, cli: &CliOverrides) -> Result<HostRuntimeConfig> {
    let hp = &app.host;
    let mut allow_peers = HashSet::new();
    for raw in hp.allow_peers.iter().chain(cli.allow_peers.iter()) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            allow_peers.insert(parse_endpoint_id(trimmed)?);
        }
    }

    let transfer_dir = resolve_data_path(
        cli.transfer_dir
            .as_deref()
            .or(hp.transfer_dir.as_deref())
            .unwrap_or_else(|| Path::new(DEFAULT_TRANSFER_DIR)),
    );
    let max_upload_file_mb =
        clamp_upload_file_mb(hp.max_upload_file_mb.unwrap_or(DEFAULT_MAX_UPLOAD_FILE_MB));
    let max_transfer_dir_mb =
        clamp_transfer_dir_mb(hp.max_transfer_dir_mb.unwrap_or(DEFAULT_MAX_TRANSFER_DIR_MB));

    Ok(HostRuntimeConfig {
        allow_peers: Arc::new(allow_peers),
        access_token: resolve_host_token(app, cli.access_token.as_deref()).map(Arc::new),
        transfer_dir: Arc::new(transfer_dir),
        enable_file_transfer: !cli.no_file_transfer && hp.file_transfer.unwrap_or(true),
        max_upload_file_mb,
        max_transfer_dir_mb,
        allow_input: !cli.no_input && hp.allow_input.unwrap_or(true),
        enable_clipboard: !cli.no_clipboard && hp.clipboard.unwrap_or(true),
        enable_audio: !cli.no_audio && hp.audio.unwrap_or(true),
        default_monitor: cli.monitor.or(hp.monitor).unwrap_or(DEFAULT_MONITOR),
        default_bitrate_kbps: cli
            .bitrate_kbps
            .or(hp.bitrate_kbps)
            .unwrap_or(DEFAULT_BITRATE_KBPS),
    })
}

/// 将 `meshdesk.toml` 与 CLI 覆盖参数合并为完整的 `ResolvedRuntime`。
pub fn resolve_runtime(app: &AppConfig, cli: &CliOverrides) -> Result<ResolvedRuntime> {
    let relay_url = resolve_relay_url(app, cli.relay_url.as_ref())?;
    let key_path = resolve_key_path(app, cli.key_path.as_deref());
    let host = resolve_host_config(app, cli)?;
    let client_token = resolve_client_token(app, cli.access_token.as_deref());

    let cp = &app.client;
    let max_screenshots_mb =
        clamp_screenshots_mb(cp.max_screenshots_mb.unwrap_or(DEFAULT_MAX_SCREENSHOTS_MB));
    let storage_policy = StoragePolicy::from_mb(
        host.transfer_dir.as_ref().clone(),
        host.max_upload_file_mb,
        host.max_transfer_dir_mb,
        max_screenshots_mb,
    );

    let ticket = non_empty_trimmed(cli.ticket.as_deref());
    let peer_id = if ticket.is_some() {
        None
    } else {
        non_empty_trimmed(cli.peer_id.as_deref())
            .or_else(|| non_empty_trimmed(cp.peer_id.as_deref()))
    };

    let session = RemoteSessionSpec {
        ticket: ticket.clone(),
        peer_id: peer_id.clone(),
        relay_url: relay_url.as_ref().map(ToString::to_string),
        key_path: key_path.clone(),
        access_token: client_token.clone(),
        enable_n0_discovery: cli.enable_n0_discovery,
        max_width: cli.max_width.or(cp.max_width).unwrap_or(DEFAULT_MAX_WIDTH),
        fps: clamp_fps(cli.fps.or(cp.fps).unwrap_or(DEFAULT_FPS)),
        bitrate_kbps: cli
            .bitrate_kbps
            .or(cp.bitrate_kbps)
            .unwrap_or(DEFAULT_BITRATE_KBPS),
        monitor: cli.monitor.or(cp.monitor).unwrap_or(DEFAULT_MONITOR),
        view_only: cli.view_only || cp.view_only.unwrap_or(false),
        enable_clipboard: !cli.no_clipboard && cp.clipboard.unwrap_or(true),
        enable_audio: !cli.no_audio && cp.audio.unwrap_or(true),
        auto_reconnect: !cli.no_reconnect && cp.auto_reconnect.unwrap_or(true),
        max_screenshots_mb,
        auto_aspect_snap: cp.auto_aspect_snap.unwrap_or(true),
        scale_filter: normalize_scale_filter(cp.scale_filter.as_deref()),
        match_host_display_mode: cp.match_host_display_mode.unwrap_or(false),
        preferred_remote_resolution: cp
            .preferred_remote_resolution
            .as_deref()
            .and_then(parse_resolution_preset)
            .map(|(w, h)| format!("{w}x{h}")),
    };

    let file_transfer = if cli.list_remote_files {
        Some(FileTransferJob {
            ticket: ticket.clone(),
            peer_id: peer_id.clone(),
            relay_url: relay_url.clone(),
            key_path: key_path.clone(),
            access_token: client_token.clone(),
            enable_n0_discovery: cli.enable_n0_discovery,
            action: FileTransferAction::List,
        })
    } else if let Some(local_path) = cli.send_file.clone() {
        Some(FileTransferJob {
            ticket: ticket.clone(),
            peer_id: peer_id.clone(),
            relay_url: relay_url.clone(),
            key_path: key_path.clone(),
            access_token: client_token.clone(),
            enable_n0_discovery: cli.enable_n0_discovery,
            action: FileTransferAction::Push {
                local_path,
                remote_name: cli.remote_name.clone(),
            },
        })
    } else {
        cli.pull_file.clone().map(|remote_name| FileTransferJob {
            ticket: ticket.clone(),
            peer_id: peer_id.clone(),
            relay_url: relay_url.clone(),
            key_path: key_path.clone(),
            access_token: client_token.clone(),
            enable_n0_discovery: cli.enable_n0_discovery,
            action: FileTransferAction::Pull {
                remote_name,
                out: cli.out.clone(),
            },
        })
    };

    let diagnostic = if cli.interactive {
        Some(DiagnosticJob {
            ticket,
            peer_id,
            relay_url: relay_url.clone(),
            key_path: key_path.clone(),
            access_token: client_token,
            enable_n0_discovery: cli.enable_n0_discovery,
            mode: DiagnosticMode::Interactive,
        })
    } else if cli.ping_only {
        Some(DiagnosticJob {
            ticket,
            peer_id,
            relay_url: relay_url.clone(),
            key_path: key_path.clone(),
            access_token: client_token,
            enable_n0_discovery: cli.enable_n0_discovery,
            mode: DiagnosticMode::Ping {
                count: cli.count,
                interval_ms: cli.interval_ms,
            },
        })
    } else {
        None
    };

    let host_enabled = !cli.no_host && app.host.enabled.unwrap_or(true);

    Ok(ResolvedRuntime {
        relay_url,
        key_path,
        host_enabled,
        host,
        session,
        file_transfer,
        diagnostic,
        storage_policy,
    })
}

/// 从桌面控制台当前草稿配置与用户输入目标构造强类型 `RemoteSessionSpec`，
/// 自动区分连接凭证（Ticket）与节点 ID（EndpointId）并验证合法性。
pub fn build_session_spec_from_app(
    app: &AppConfig,
    raw_target: &str,
    force_view_only: bool,
    fallback_relay: Option<&RelayUrl>,
    fallback_key_path: Option<&Path>,
) -> Result<RemoteSessionSpec> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        bail!("请先输入远端节点 ID 或连接凭证");
    }

    let relay_url = match resolve_relay_url(app, None)? {
        Some(url) => Some(url),
        None => fallback_relay.cloned(),
    };

    let (ticket, peer_id) = if resolve_target_addr(Some(trimmed), None, relay_url.as_ref()).is_ok()
    {
        (Some(trimmed.to_string()), None)
    } else {
        resolve_target_addr(None, Some(trimmed), relay_url.as_ref())
            .context("目标地址既不是有效的连接凭证，也不是有效的节点 ID")?;
        (None, Some(trimmed.to_string()))
    };

    let key_path = if app.key_path.is_some()
        || app.host.key_path.is_some()
        || app.client.key_path.is_some()
    {
        resolve_key_path(app, None)
    } else if let Some(fb) = fallback_key_path {
        fb.to_path_buf()
    } else {
        resolve_key_path(app, None)
    };

    let cp = &app.client;
    Ok(RemoteSessionSpec {
        ticket,
        peer_id,
        relay_url: relay_url.as_ref().map(ToString::to_string),
        key_path,
        access_token: resolve_client_token(app, None),
        enable_n0_discovery: false,
        max_width: cp.max_width.unwrap_or(DEFAULT_MAX_WIDTH),
        fps: clamp_fps(cp.fps.unwrap_or(DEFAULT_FPS)),
        bitrate_kbps: cp.bitrate_kbps.unwrap_or(DEFAULT_BITRATE_KBPS),
        monitor: cp.monitor.unwrap_or(DEFAULT_MONITOR),
        view_only: force_view_only || cp.view_only.unwrap_or(false),
        enable_clipboard: cp.clipboard.unwrap_or(true),
        enable_audio: cp.audio.unwrap_or(true),
        auto_reconnect: cp.auto_reconnect.unwrap_or(true),
        max_screenshots_mb: clamp_screenshots_mb(
            cp.max_screenshots_mb.unwrap_or(DEFAULT_MAX_SCREENSHOTS_MB),
        ),
        auto_aspect_snap: cp.auto_aspect_snap.unwrap_or(true),
        scale_filter: normalize_scale_filter(cp.scale_filter.as_deref()),
        match_host_display_mode: cp.match_host_display_mode.unwrap_or(false),
        preferred_remote_resolution: cp
            .preferred_remote_resolution
            .as_deref()
            .and_then(parse_resolution_preset)
            .map(|(w, h)| format!("{w}x{h}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn sample_peer_id(seed: u8) -> String {
        SecretKey::from_bytes(&[seed; 32]).public().to_string()
    }

    fn local_relay_str(port: u16) -> String {
        format!("http://{}:{}", "127.0.0.1", port)
    }

    #[test]
    fn resolve_runtime_enforces_precedence_and_clamps() {
        let peer_a = sample_peer_id(1);
        let peer_b = sample_peer_id(2);
        let top_relay = local_relay_str(3340);
        let cli_relay = local_relay_str(3341);

        let mut app = AppConfig {
            relay_url: Some(top_relay),
            access_token: Some("top-secret".to_string()),
            ..AppConfig::default()
        };
        app.host.access_token = Some("host-secret".to_string());
        app.host.allow_peers = vec![peer_a.clone()];
        app.host.max_upload_file_mb = Some(999_999);
        app.host.max_transfer_dir_mb = Some(1);
        app.client.peer_id = Some(peer_a);
        app.client.fps = Some(120);
        app.client.max_screenshots_mb = Some(9999);
        app.client.clipboard = Some(true);

        let cli = CliOverrides {
            relay_url: Some(cli_relay.parse().unwrap()),
            access_token: Some("cli-secret".to_string()),
            allow_peers: vec![peer_b],
            no_clipboard: true,
            ping_only: true,
            count: 5,
            interval_ms: 250,
            ..Default::default()
        };

        let resolved = resolve_runtime(&app, &cli).unwrap();
        assert_eq!(
            resolved
                .relay_url
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some(format!("{cli_relay}/").as_str())
        );
        assert_eq!(
            resolved.host.access_token.as_deref().map(String::as_str),
            Some("cli-secret")
        );
        assert_eq!(resolved.session.access_token.as_deref(), Some("cli-secret"));
        assert_eq!(resolved.host.allow_peers.len(), 2);
        assert_eq!(resolved.host.max_upload_file_mb, MAX_UPLOAD_FILE_MB);
        assert_eq!(resolved.host.max_transfer_dir_mb, MIN_TRANSFER_DIR_MB);
        assert_eq!(resolved.session.fps, MAX_FPS);
        assert_eq!(resolved.session.max_screenshots_mb, MAX_SCREENSHOTS_MB);
        assert!(!resolved.host.enable_clipboard);
        assert!(!resolved.session.enable_clipboard);
        assert!(resolved.file_transfer.is_none());
        match resolved.diagnostic.expect("diagnostic job").mode {
            DiagnosticMode::Ping { count, interval_ms } => {
                assert_eq!(count, 5);
                assert_eq!(interval_ms, 250);
            }
            DiagnosticMode::Interactive => panic!("expected ping mode"),
        }
    }

    #[test]
    fn session_spec_json_roundtrip_preserves_secret_and_clamps_bounds() {
        let mut spec = RemoteSessionSpec {
            ticket: None,
            peer_id: Some(sample_peer_id(7)),
            relay_url: Some(local_relay_str(3342)),
            key_path: PathBuf::from("/tmp/meshdesk.key"),
            access_token: Some("super-secret-token!@#".to_string()),
            enable_n0_discovery: true,
            max_width: 1920,
            fps: 250,
            bitrate_kbps: 8000,
            monitor: 1,
            view_only: true,
            enable_clipboard: false,
            enable_audio: true,
            auto_reconnect: false,
            max_screenshots_mb: 1,
            auto_aspect_snap: false,
            scale_filter: "bilinear".to_string(),
            match_host_display_mode: true,
            preferred_remote_resolution: Some("1920x1080".to_string()),
        };

        let json = spec.to_json().unwrap();
        let decoded = RemoteSessionSpec::from_json(&json).unwrap();
        spec.fps = MAX_FPS;
        spec.max_screenshots_mb = MIN_SCREENSHOTS_MB;
        assert_eq!(decoded, spec);
        assert!(decoded.parsed_relay_url().unwrap().is_some());
        assert_eq!(parse_resolution_preset("2560×1440"), Some((2560, 1440)));
        assert_eq!(parse_resolution_preset("auto"), None);
    }

    #[test]
    fn build_session_spec_from_app_inherits_fallbacks_and_view_only() {
        let target_peer = sample_peer_id(9);
        let fallback_str = local_relay_str(3343);
        let fallback_relay: RelayUrl = fallback_str.parse().unwrap();
        let fallback_key = PathBuf::from("/tmp/custom.key");

        let mut app = AppConfig {
            access_token: Some("shared-pass".to_string()),
            ..AppConfig::default()
        };
        app.client.max_width = Some(2560);
        app.client.fps = Some(60);
        app.client.max_screenshots_mb = Some(512);

        let spec = build_session_spec_from_app(
            &app,
            &target_peer,
            true,
            Some(&fallback_relay),
            Some(&fallback_key),
        )
        .unwrap();

        assert_eq!(spec.peer_id.as_deref(), Some(target_peer.as_str()));
        assert!(spec.ticket.is_none());
        assert_eq!(
            spec.relay_url.as_deref(),
            Some(format!("{fallback_str}/").as_str())
        );
        assert_eq!(spec.key_path, fallback_key);
        assert_eq!(spec.access_token.as_deref(), Some("shared-pass"));
        assert_eq!(spec.max_width, 2560);
        assert_eq!(spec.fps, 60);
        assert_eq!(spec.max_screenshots_mb, 512);
        assert!(spec.view_only);

        let err = build_session_spec_from_app(&app, "not-a-valid-peer", false, None, None);
        assert!(err.is_err());
    }
}
