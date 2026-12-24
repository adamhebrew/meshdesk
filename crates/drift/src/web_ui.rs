use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use drift_media::capture::ScreenCapturer;
use drift_proto::{
    ALPN, ALPN_FILE, ControlMessage, FileRequest, FileResponse, read_frame, write_frame,
};
use drift_transport::{
    config::{AppConfig, load_app_config, save_app_config},
    format_ticket,
    path::inspect_active_path,
    resolve_target_addr,
};
use iroh::{Endpoint, RelayUrl};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

use crate::autostart::{
    AutostartStatusInfo, install_autostart, query_autostart_status, uninstall_autostart,
};
use crate::host_service::HostRuntimeConfig;

const INDEX_HTML: &str = include_str!("../ui/index.html");
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const HTTP_SCHEME: &str = "http";

/// 内置 Web 控制台共享状态。
pub struct WebUiContext {
    pub endpoint: Endpoint,
    pub host_cfg: Arc<RwLock<HostRuntimeConfig>>,
    pub app_cfg: RwLock<AppConfig>,
    pub config_path: PathBuf,
    pub explicit_config: Option<PathBuf>,
    pub active_relay_url: Option<RelayUrl>,
    pub active_key_path: PathBuf,
    pub mode_label: String,
    pub ui_url: String,
}

#[derive(Debug, Serialize)]
struct MonitorDto {
    index: usize,
    name: String,
    width: u16,
    height: u16,
    is_primary: bool,
}

#[derive(Debug, Serialize)]
struct StateResponse {
    endpoint_id: String,
    ticket: String,
    os: &'static str,
    arch: &'static str,
    version: &'static str,
    mode: String,
    config_path: String,
    ui_url: String,
    active_relay_url: Option<String>,
    config: AppConfig,
    monitors: Vec<MonitorDto>,
    autostart: AutostartStatusInfo,
}

#[derive(Debug, Serialize)]
struct SaveConfigResponse {
    ok: bool,
    message: String,
    restart_required: bool,
    config: AppConfig,
    toml_preview: String,
}

#[derive(Debug, Serialize)]
struct TomlPreviewResponse {
    ok: bool,
    path: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct AutostartActionResponse {
    ok: bool,
    message: String,
    autostart: AutostartStatusInfo,
}

#[derive(Debug, Deserialize)]
struct ConnectRequest {
    target: String,
    relay_url: Option<String>,
    access_token: Option<String>,
    max_width: Option<u16>,
    fps: Option<u8>,
    bitrate_kbps: Option<u32>,
    monitor: Option<usize>,
    view_only: Option<bool>,
    clipboard: Option<bool>,
    audio: Option<bool>,
    auto_reconnect: Option<bool>,
}

#[derive(Debug, Serialize)]
struct ConnectResponse {
    ok: bool,
    message: String,
    pid: u32,
}

#[derive(Debug, Deserialize)]
struct PingRequest {
    target: String,
    relay_url: Option<String>,
}

#[derive(Debug, Serialize)]
struct PingResponse {
    ok: bool,
    path_kind: String,
    path_detail: String,
    rtt_ms: f64,
    host_note: String,
}

#[derive(Debug, Deserialize)]
struct ListFilesRequest {
    target: String,
    relay_url: Option<String>,
    access_token: Option<String>,
}

#[derive(Debug, Serialize)]
struct FileItemDto {
    name: String,
    size: u64,
}

#[derive(Debug, Serialize)]
struct ListFilesResponse {
    ok: bool,
    dir: String,
    files: Vec<FileItemDto>,
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    ok: bool,
    error: String,
}

/// 启动仅监听 `127.0.0.1` 的内置 Web 控制台 HTTP 服务，返回实际访问 URL 与后台任务句柄。
#[allow(clippy::too_many_arguments)]
pub async fn spawn_web_ui_server(
    preferred_port: u16,
    endpoint: Endpoint,
    host_cfg: Arc<RwLock<HostRuntimeConfig>>,
    initial_cfg: AppConfig,
    config_path: PathBuf,
    explicit_config: Option<PathBuf>,
    active_relay_url: Option<RelayUrl>,
    active_key_path: PathBuf,
    mode_label: String,
) -> Result<(String, tokio::task::JoinHandle<()>)> {
    let bind_addr = SocketAddr::from(([127, 0, 0, 1], preferred_port));
    let listener = match TcpListener::bind(bind_addr).await {
        Ok(l) => l,
        Err(err) if preferred_port != 0 => {
            warn!(
                port = preferred_port,
                %err,
                "preferred web UI port busy; falling back to an available loopback port"
            );
            TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
                .await
                .context("failed to bind fallback loopback port for web UI")?
        }
        Err(err) => return Err(err).context("failed to bind loopback port for web UI"),
    };

    let actual_port = listener.local_addr()?.port();
    let ui_url = format!("{HTTP_SCHEME}://127.0.0.1:{actual_port}");

    let ctx = Arc::new(WebUiContext {
        endpoint,
        host_cfg,
        app_cfg: RwLock::new(initial_cfg),
        config_path,
        explicit_config,
        active_relay_url,
        active_key_path,
        mode_label,
        ui_url: ui_url.clone(),
    });

    info!(url = %ui_url, "drift local Web Console listening");

    let handle = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _peer)) => {
                    let ctx_ref = Arc::clone(&ctx);
                    tokio::spawn(async move {
                        if let Err(err) = handle_connection(stream, ctx_ref).await {
                            debug!(%err, "web UI connection error");
                        }
                    });
                }
                Err(err) => {
                    warn!(%err, "web UI accept error");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    });

    Ok((ui_url, handle))
}

/// 检测本机指定端口是否已有正在运行的 `drift` Web 控制台实例（用于双击应用图标时的单实例唤起）。
pub async fn probe_existing_instance(port: u16) -> Option<String> {
    if port == 0 {
        return None;
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = tokio::time::timeout(Duration::from_millis(250), TcpStream::connect(addr))
        .await
        .ok()?
        .ok()?;
    let req = format!(
        "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    tokio::time::timeout(Duration::from_millis(250), stream.write_all(req.as_bytes()))
        .await
        .ok()?
        .ok()?;
    let mut buf = [0u8; 512];
    let n = tokio::time::timeout(Duration::from_millis(250), stream.read(&mut buf))
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&buf[..n]);
    if text.contains("\"endpoint_id\"") {
        Some(format!("{HTTP_SCHEME}://127.0.0.1:{port}"))
    } else {
        None
    }
}

/// 使用操作系统默认浏览器打开内置 Web 控制台。
pub fn open_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let res = Command::new("open").arg(url).spawn();

    #[cfg(target_os = "windows")]
    let res = {
        use std::os::windows::process::CommandExt;
        Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(0x0800_0000)
            .spawn()
    };

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let res = Command::new("xdg-open").arg(url).spawn();

    if let Err(err) = res {
        warn!(%err, %url, "failed to launch default browser automatically");
    }
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    host: Option<String>,
    origin: Option<String>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<ParsedHttpRequest>> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            bail!("HTTP header too large");
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            bail!("unexpected EOF while reading HTTP headers");
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let header_str = std::str::from_utf8(&buf[..header_end])
        .context("HTTP headers are not valid UTF-8")?;
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next().context("missing HTTP request line")?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().context("missing HTTP method")?.to_string();
    let raw_target = parts.next().context("missing HTTP path")?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_string();

    let mut content_length: usize = 0;
    let mut host = None;
    let mut origin = None;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let value = val.trim();
            match key.as_str() {
                "content-length" => {
                    content_length = value.parse().context("invalid Content-Length")?;
                }
                "host" => host = Some(value.to_string()),
                "origin" => origin = Some(value.to_string()),
                _ => {}
            }
        }
    }

    if content_length > MAX_BODY_BYTES {
        bail!("HTTP body exceeds limit");
    }

    let body_start = header_end + 4;
    let mut body = Vec::with_capacity(content_length);
    if buf.len() > body_start {
        let take = (buf.len() - body_start).min(content_length);
        body.extend_from_slice(&buf[body_start..body_start + take]);
    }

    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(tmp.len());
        let n = stream.read(&mut tmp[..to_read]).await?;
        if n == 0 {
            bail!("unexpected EOF while reading HTTP body");
        }
        body.extend_from_slice(&tmp[..n]);
    }

    Ok(Some(ParsedHttpRequest {
        method,
        path,
        host,
        origin,
        body,
    }))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn is_loopback_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    lower == "127.0.0.1"
        || lower.starts_with("127.0.0.1:")
        || lower == "localhost"
        || lower.starts_with("localhost:")
        || lower == "[::1]"
        || lower.starts_with("[::1]:")
}

fn is_loopback_origin(origin: &str) -> bool {
    let lower = origin.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix(HTTP_SCHEME)
        .and_then(|s| s.strip_prefix("://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    is_loopback_host(authority)
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

async fn write_json<T: Serialize>(stream: &mut TcpStream, status: &str, payload: &T) -> Result<()> {
    let bytes = serde_json::to_vec(payload)?;
    write_http_response(stream, status, "application/json; charset=utf-8", &bytes).await
}

async fn write_error(stream: &mut TcpStream, status: &str, msg: impl Into<String>) -> Result<()> {
    write_json(
        stream,
        status,
        &ErrorResponse {
            ok: false,
            error: msg.into(),
        },
    )
    .await
}

async fn handle_connection(mut stream: TcpStream, ctx: Arc<WebUiContext>) -> Result<()> {
    let Some(req) = read_http_request(&mut stream).await? else {
        return Ok(());
    };

    if let Some(host) = &req.host
        && !is_loopback_host(host)
    {
        return write_error(&mut stream, "403 Forbidden", "forbidden host header").await;
    }
    if req.method != "GET"
        && let Some(origin) = &req.origin
        && !is_loopback_origin(origin)
    {
        return write_error(&mut stream, "403 Forbidden", "cross-origin request blocked").await;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes(),
            )
            .await
        }
        ("GET", "/api/state") => handle_get_state(&mut stream, &ctx).await,
        ("GET", "/api/monitors") => {
            let monitors = list_monitors_dto();
            write_json(&mut stream, "200 OK", &monitors).await
        }
        ("GET", "/api/config/toml") => handle_get_toml(&mut stream, &ctx).await,
        ("POST", "/api/config") => handle_save_config(&mut stream, &ctx, &req.body).await,
        ("POST", "/api/autostart/install") => handle_autostart_install(&mut stream, &ctx).await,
        ("POST", "/api/autostart/uninstall") => handle_autostart_uninstall(&mut stream).await,
        ("POST", "/api/connect") => handle_connect(&mut stream, &ctx, &req.body).await,
        ("POST", "/api/ping") => handle_ping(&mut stream, &ctx, &req.body).await,
        ("POST", "/api/files/list") => handle_list_files(&mut stream, &ctx, &req.body).await,
        _ => write_error(&mut stream, "404 Not Found", "endpoint not found").await,
    }
}

fn list_monitors_dto() -> Vec<MonitorDto> {
    ScreenCapturer::list_monitors()
        .unwrap_or_default()
        .into_iter()
        .map(|m| MonitorDto {
            index: m.index,
            name: m.name,
            width: m.width,
            height: m.height,
            is_primary: m.is_primary,
        })
        .collect()
}

fn current_autostart_info() -> AutostartStatusInfo {
    query_autostart_status().unwrap_or_else(|err| AutostartStatusInfo {
        supported: true,
        installed: false,
        running: false,
        state: "查询失败".to_string(),
        detail: err.to_string(),
    })
}

async fn handle_get_state(stream: &mut TcpStream, ctx: &WebUiContext) -> Result<()> {
    let config = ctx.app_cfg.read().unwrap_or_else(|e| e.into_inner()).clone();
    let monitors = tokio::task::spawn_blocking(list_monitors_dto)
        .await
        .unwrap_or_default();
    let autostart = tokio::task::spawn_blocking(current_autostart_info)
        .await
        .unwrap_or_else(|_| AutostartStatusInfo {
            supported: false,
            installed: false,
            running: false,
            state: "未知".to_string(),
            detail: String::new(),
        });

    let resp = StateResponse {
        endpoint_id: ctx.endpoint.id().to_string(),
        ticket: format_ticket(&ctx.endpoint).to_string(),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        version: env!("CARGO_PKG_VERSION"),
        mode: ctx.mode_label.clone(),
        config_path: ctx.config_path.display().to_string(),
        ui_url: ctx.ui_url.clone(),
        active_relay_url: ctx.active_relay_url.as_ref().map(|u| u.to_string()),
        config,
        monitors,
        autostart,
    };
    write_json(stream, "200 OK", &resp).await
}

async fn handle_get_toml(stream: &mut TcpStream, ctx: &WebUiContext) -> Result<()> {
    let content = match std::fs::read_to_string(&ctx.config_path) {
        Ok(raw) => raw,
        Err(_) => {
            let cfg = ctx.app_cfg.read().unwrap_or_else(|e| e.into_inner()).clone();
            toml::to_string_pretty(&cfg).unwrap_or_default()
        }
    };
    write_json(
        stream,
        "200 OK",
        &TomlPreviewResponse {
            ok: true,
            path: ctx.config_path.display().to_string(),
            content,
        },
    )
    .await
}

fn normalize_opt_string(opt: &mut Option<String>) {
    if let Some(s) = opt {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            *opt = None;
        } else {
            *s = trimmed.to_string();
        }
    }
}

fn normalize_opt_path(opt: &mut Option<PathBuf>) {
    if let Some(p) = opt {
        let trimmed = p.to_string_lossy().trim().to_string();
        if trimmed.is_empty() {
            *opt = None;
        } else {
            *p = PathBuf::from(trimmed);
        }
    }
}

async fn handle_save_config(
    stream: &mut TcpStream,
    ctx: &WebUiContext,
    body: &[u8],
) -> Result<()> {
    let mut next_cfg: AppConfig = match serde_json::from_slice(body) {
        Ok(c) => c,
        Err(err) => {
            return write_error(
                stream,
                "400 Bad Request",
                format!("配置 JSON 格式错误：{err}"),
            )
            .await;
        }
    };

    normalize_opt_string(&mut next_cfg.relay_url);
    normalize_opt_string(&mut next_cfg.access_token);
    normalize_opt_path(&mut next_cfg.key_path);

    normalize_opt_string(&mut next_cfg.host.relay_url);
    normalize_opt_string(&mut next_cfg.host.access_token);
    normalize_opt_path(&mut next_cfg.host.key_path);
    normalize_opt_path(&mut next_cfg.host.transfer_dir);
    next_cfg.host.allow_peers = next_cfg
        .host
        .allow_peers
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    normalize_opt_string(&mut next_cfg.client.relay_url);
    normalize_opt_string(&mut next_cfg.client.peer_id);
    normalize_opt_string(&mut next_cfg.client.access_token);
    normalize_opt_path(&mut next_cfg.client.key_path);

    if let Some(fps) = next_cfg.client.fps {
        next_cfg.client.fps = Some(fps.clamp(5, 60));
    }

    for raw in [
        next_cfg.relay_url.as_deref(),
        next_cfg.host.relay_url.as_deref(),
        next_cfg.client.relay_url.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Err(err) = raw.parse::<RelayUrl>() {
            return write_error(
                stream,
                "400 Bad Request",
                format!("中继地址 `{raw}` 无效：{err}"),
            )
            .await;
        }
    }

    let next_host_runtime = match HostRuntimeConfig::from_app_config(&next_cfg) {
        Ok(h) => h,
        Err(err) => {
            return write_error(
                stream,
                "400 Bad Request",
                format!("被控端配置校验失败：{err}"),
            )
            .await;
        }
    };

    let toml_preview = match save_app_config(&ctx.config_path, &next_cfg) {
        Ok(rendered) => rendered,
        Err(err) => {
            return write_error(
                stream,
                "500 Internal Server Error",
                format!("保存配置文件失败：{err}"),
            )
            .await;
        }
    };

    {
        let mut guard = ctx.host_cfg.write().unwrap_or_else(|e| e.into_inner());
        *guard = next_host_runtime;
    }
    {
        let mut guard = ctx.app_cfg.write().unwrap_or_else(|e| e.into_inner());
        *guard = next_cfg.clone();
    }

    let effective_relay = next_cfg
        .relay_url
        .as_deref()
        .or(next_cfg.host.relay_url.as_deref())
        .or(next_cfg.client.relay_url.as_deref());
    let active_relay_str = ctx.active_relay_url.as_ref().map(|u| u.to_string());
    let relay_changed = effective_relay != active_relay_str.as_deref();

    let effective_key = next_cfg
        .key_path
        .clone()
        .or_else(|| next_cfg.host.key_path.clone())
        .or_else(|| next_cfg.client.key_path.clone())
        .unwrap_or_else(|| PathBuf::from("drift.key"));
    let key_changed = effective_key != ctx.active_key_path;
    let restart_required = relay_changed || key_changed;

    let message = if restart_required {
        "配置已保存至 drift.toml（被控参数已即时生效；中继地址或私钥路径变更将在重启 drift 后生效）"
            .to_string()
    } else {
        "配置已保存至 drift.toml，本机被控服务参数已即时热重载！".to_string()
    };

    write_json(
        stream,
        "200 OK",
        &SaveConfigResponse {
            ok: true,
            message,
            restart_required,
            config: next_cfg,
            toml_preview,
        },
    )
    .await
}

async fn handle_autostart_install(stream: &mut TcpStream, ctx: &WebUiContext) -> Result<()> {
    let cfg_opt = ctx.explicit_config.clone();
    let res = tokio::task::spawn_blocking(move || install_autostart(cfg_opt.as_ref()))
        .await
        .map_err(|e| anyhow::anyhow!("autostart task failed: {e}"))?;

    match res {
        Ok(()) => {
            let autostart = tokio::task::spawn_blocking(current_autostart_info)
                .await
                .unwrap_or_else(|_| current_autostart_info());
            write_json(
                stream,
                "200 OK",
                &AutostartActionResponse {
                    ok: true,
                    message: "开机后台自启已安装并启动！".to_string(),
                    autostart,
                },
            )
            .await
        }
        Err(err) => write_error(stream, "500 Internal Server Error", err.to_string()).await,
    }
}

async fn handle_autostart_uninstall(stream: &mut TcpStream) -> Result<()> {
    let res = tokio::task::spawn_blocking(uninstall_autostart)
        .await
        .map_err(|e| anyhow::anyhow!("autostart task failed: {e}"))?;

    match res {
        Ok(()) => {
            let autostart = tokio::task::spawn_blocking(current_autostart_info)
                .await
                .unwrap_or_else(|_| current_autostart_info());
            write_json(
                stream,
                "200 OK",
                &AutostartActionResponse {
                    ok: true,
                    message: "已停止并卸载开机后台自启。".to_string(),
                    autostart,
                },
            )
            .await
        }
        Err(err) => write_error(stream, "500 Internal Server Error", err.to_string()).await,
    }
}

fn parse_target_auto(
    raw_target: &str,
    relay_url: Option<&RelayUrl>,
) -> Result<(bool, iroh::EndpointAddr)> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        bail!("请先填写远端 Endpoint ID 或 Ticket");
    }
    if let Ok(addr) = resolve_target_addr(Some(trimmed), None, relay_url) {
        return Ok((true, addr));
    }
    let addr = resolve_target_addr(None, Some(trimmed), relay_url)?;
    Ok((false, addr))
}

async fn handle_connect(stream: &mut TcpStream, ctx: &WebUiContext, body: &[u8]) -> Result<()> {
    let req: ConnectRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(err) => {
            return write_error(stream, "400 Bad Request", format!("请求格式错误：{err}")).await;
        }
    };

    let saved = ctx.app_cfg.read().unwrap_or_else(|e| e.into_inner()).clone();
    let relay_str = req
        .relay_url
        .filter(|s| !s.trim().is_empty())
        .or_else(|| saved.client.relay_url.clone())
        .or_else(|| saved.relay_url.clone())
        .or_else(|| ctx.active_relay_url.as_ref().map(|u| u.to_string()));
    let relay_parsed: Option<RelayUrl> = match &relay_str {
        Some(raw) => match raw.trim().parse() {
            Ok(u) => Some(u),
            Err(err) => {
                return write_error(stream, "400 Bad Request", format!("中继地址无效：{err}"))
                    .await;
            }
        },
        None => None,
    };

    let (is_ticket, _) = match parse_target_auto(&req.target, relay_parsed.as_ref()) {
        Ok(v) => v,
        Err(err) => {
            return write_error(stream, "400 Bad Request", format!("目标地址无效：{err}")).await;
        }
    };

    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(err) => {
            return write_error(
                stream,
                "500 Internal Server Error",
                format!("无法定位 drift 可执行文件：{err}"),
            )
            .await;
        }
    };

    let mut cmd = Command::new(exe);
    cmd.arg("--no-host").arg("--no-ui");

    if let Some(cfg_path) = &ctx.explicit_config {
        cmd.arg("--config").arg(cfg_path);
    }

    if is_ticket {
        cmd.arg("--ticket").arg(req.target.trim());
    } else {
        cmd.arg("--peer-id").arg(req.target.trim());
    }

    if let Some(relay) = relay_str.filter(|s| !s.trim().is_empty()) {
        cmd.arg("--relay-url").arg(relay.trim());
    }
    let token = req
        .access_token
        .filter(|s| !s.is_empty())
        .or(saved.client.access_token)
        .or(saved.access_token);
    if let Some(tok) = token {
        cmd.arg("--access-token").arg(tok);
    }
    if let Some(w) = req.max_width {
        cmd.arg("--max-width").arg(w.to_string());
    }
    if let Some(fps) = req.fps {
        cmd.arg("--fps").arg(fps.clamp(5, 60).to_string());
    }
    if let Some(br) = req.bitrate_kbps {
        cmd.arg("--bitrate-kbps").arg(br.to_string());
    }
    if let Some(mon) = req.monitor {
        cmd.arg("--monitor").arg(mon.to_string());
    }
    if req.view_only.unwrap_or(false) {
        cmd.arg("--view-only");
    }
    if !req.clipboard.unwrap_or(true) {
        cmd.arg("--no-clipboard");
    }
    if !req.audio.unwrap_or(true) {
        cmd.arg("--no-audio");
    }
    if !req.auto_reconnect.unwrap_or(true) {
        cmd.arg("--no-reconnect");
    }

    match cmd.spawn() {
        Ok(child) => {
            let pid = child.id();
            info!(pid, target = %req.target.trim(), "launched remote desktop window from Web Console");
            write_json(
                stream,
                "200 OK",
                &ConnectResponse {
                    ok: true,
                    message: format!("已拉起远控桌面窗口（PID: {pid}）"),
                    pid,
                },
            )
            .await
        }
        Err(err) => {
            write_error(
                stream,
                "500 Internal Server Error",
                format!("启动远控窗口失败：{err}"),
            )
            .await
        }
    }
}

async fn handle_ping(stream: &mut TcpStream, ctx: &WebUiContext, body: &[u8]) -> Result<()> {
    let req: PingRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(err) => {
            return write_error(stream, "400 Bad Request", format!("请求格式错误：{err}")).await;
        }
    };

    let relay_parsed: Option<RelayUrl> = match req.relay_url.filter(|s| !s.trim().is_empty()) {
        Some(raw) => match raw.trim().parse() {
            Ok(u) => Some(u),
            Err(err) => {
                return write_error(stream, "400 Bad Request", format!("中继地址无效：{err}"))
                    .await;
            }
        },
        None => ctx.active_relay_url.clone(),
    };

    let (_, target_addr) = match parse_target_auto(&req.target, relay_parsed.as_ref()) {
        Ok(v) => v,
        Err(err) => {
            return write_error(stream, "400 Bad Request", format!("目标地址无效：{err}")).await;
        }
    };

    let ep = ctx.endpoint.clone();
    let probe = tokio::time::timeout(Duration::from_secs(12), async move {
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
                payload: "web-ui-probe".to_string(),
            },
        )
        .await?;
        let reply = read_frame::<_, ControlMessage>(&mut recv).await?;
        let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let snap = inspect_active_path(&conn);
        let _ = send.finish();
        conn.close(0u32.into(), b"probe done");
        let host_note = match reply {
            Some(ControlMessage::Pong { host_note, .. }) => host_note,
            _ => String::new(),
        };
        Ok::<_, anyhow::Error>(PingResponse {
            ok: true,
            path_kind: snap.kind.to_string(),
            path_detail: snap.to_string(),
            rtt_ms: (rtt_ms * 100.0).round() / 100.0,
            host_note,
        })
    })
    .await;

    match probe {
        Ok(Ok(resp)) => write_json(stream, "200 OK", &resp).await,
        Ok(Err(err)) => write_error(stream, "502 Bad Gateway", err.to_string()).await,
        Err(_) => write_error(stream, "504 Gateway Timeout", "探测超时（12秒内未收到回应）").await,
    }
}

async fn handle_list_files(stream: &mut TcpStream, ctx: &WebUiContext, body: &[u8]) -> Result<()> {
    let req: ListFilesRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(err) => {
            return write_error(stream, "400 Bad Request", format!("请求格式错误：{err}")).await;
        }
    };

    let saved = load_app_config(ctx.explicit_config.as_deref()).unwrap_or_default();
    let relay_parsed: Option<RelayUrl> = match req.relay_url.filter(|s| !s.trim().is_empty()) {
        Some(raw) => match raw.trim().parse() {
            Ok(u) => Some(u),
            Err(err) => {
                return write_error(stream, "400 Bad Request", format!("中继地址无效：{err}"))
                    .await;
            }
        },
        None => ctx.active_relay_url.clone(),
    };

    let (_, target_addr) = match parse_target_auto(&req.target, relay_parsed.as_ref()) {
        Ok(v) => v,
        Err(err) => {
            return write_error(stream, "400 Bad Request", format!("目标地址无效：{err}")).await;
        }
    };

    let token = req
        .access_token
        .filter(|s| !s.is_empty())
        .or(saved.client.access_token)
        .or(saved.access_token);

    let ep = ctx.endpoint.clone();
    let task = tokio::time::timeout(Duration::from_secs(12), async move {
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
            Some(FileResponse::ListResult { dir, files }) => Ok(ListFilesResponse {
                ok: true,
                dir,
                files: files
                    .into_iter()
                    .map(|f| FileItemDto {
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

    match task {
        Ok(Ok(resp)) => write_json(stream, "200 OK", &resp).await,
        Ok(Err(err)) => write_error(stream, "502 Bad Gateway", err.to_string()).await,
        Err(_) => write_error(stream, "504 Gateway Timeout", "获取远端文件列表超时").await,
    }
}
