use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use iroh::RelayUrl;
use meshdesk_transport::{
    config::{
        AppConfig, DEFAULT_MAX_SCREENSHOTS_MB, DEFAULT_MAX_TRANSFER_DIR_MB,
        DEFAULT_MAX_UPLOAD_FILE_MB, resolve_data_path,
    },
    identity::{parse_endpoint_id, resolve_peer_alias},
    resolve_target_addr,
    storage::StoragePolicy,
};

use crate::host_service::HostRuntimeConfig;

use super::{
    CliOverrides, DEFAULT_BITRATE_KBPS, DEFAULT_FPS, DEFAULT_KEY_FILE, DEFAULT_MAX_WIDTH,
    DEFAULT_MONITOR, DEFAULT_TRANSFER_DIR, DiagnosticJob, DiagnosticMode, FileTransferAction,
    FileTransferJob, RemoteSessionSpec, ResolvedRuntime, clamp_fps, clamp_screenshots_mb,
    clamp_transfer_dir_mb, clamp_upload_file_mb, normalize_scale_filter, parse_resolution_preset,
};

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

fn resolve_relay_ca_cert(app: &AppConfig, cli_ca: Option<&Path>) -> Option<PathBuf> {
    let raw = cli_ca
        .or(app.relay_ca_cert.as_deref())
        .filter(|p| !p.as_os_str().is_empty())?;
    Some(resolve_data_path(raw))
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

/// 统一构造 `HostRuntimeConfig`（供 `main.rs` 启动与设置保存热重载共同复用）。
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
        codec_backend: non_empty_trimmed(app.codec_backend.as_deref()),
        unattended_access: hp.unattended_access.unwrap_or(true),
    })
}

/// 将 `meshdesk.toml` 与 CLI 覆盖参数合并为完整的 `ResolvedRuntime`。
pub fn resolve_runtime(app: &AppConfig, cli: &CliOverrides) -> Result<ResolvedRuntime> {
    let relay_url = resolve_relay_url(app, cli.relay_url.as_ref())?;
    let relay_ca_cert = resolve_relay_ca_cert(app, cli.relay_ca_cert.as_deref());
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
    } else if let Some(raw_peer) = non_empty_trimmed(cli.peer_id.as_deref())
        .or_else(|| non_empty_trimmed(cp.peer_id.as_deref()))
    {
        match resolve_peer_alias(&raw_peer, &app.devices)? {
            Some(dev) => Some(dev.peer_id.clone()),
            None => Some(raw_peer),
        }
    } else {
        None
    };

    let session = RemoteSessionSpec {
        ticket: ticket.clone(),
        peer_id: peer_id.clone(),
        relay_url: relay_url.as_ref().map(ToString::to_string),
        relay_ca_cert: relay_ca_cert.clone(),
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
            relay_ca_cert: relay_ca_cert.clone(),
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
            relay_ca_cert: relay_ca_cert.clone(),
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
            relay_ca_cert: relay_ca_cert.clone(),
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
            relay_ca_cert: relay_ca_cert.clone(),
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
            relay_ca_cert: relay_ca_cert.clone(),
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
        relay_ca_cert,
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

    let effective_target = match resolve_peer_alias(trimmed, &app.devices)? {
        Some(dev) => dev.peer_id.as_str(),
        None => trimmed,
    };
    let (ticket, peer_id) =
        if resolve_target_addr(Some(effective_target), None, relay_url.as_ref()).is_ok() {
            (Some(effective_target.to_string()), None)
        } else {
            resolve_target_addr(None, Some(effective_target), relay_url.as_ref())
                .context("目标地址既不是已保存设备别名/短码，也不是有效的连接凭证或完整节点 ID")?;
            (None, Some(effective_target.to_string()))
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
        relay_ca_cert: resolve_relay_ca_cert(app, None),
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
