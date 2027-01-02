mod access_gate;
mod datagram;
mod session_guard;
pub mod ui_bridge;
mod video_pipeline;
mod video_sender;
pub use self::ui_bridge::{HostApprovalDecision, HostUiBridge, HostUiEvent};

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arboard::Clipboard;
use iroh::{
    Endpoint, EndpointId, RelayUrl,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, Router},
};
use meshdesk_media::{
    audio::{EncodedAudioPacket, spawn_audio_capture_thread},
    clipboard::ClipboardState,
    codec_backend::CodecBackendPreference,
    display_mode::list_usable_display_modes,
};
use meshdesk_proto::{
    ALPN, ALPN_AUDIO, ALPN_AUDIO_LEGACY, ALPN_FILE, ALPN_FILE_LEGACY, ALPN_LEGACY, ALPN_V2,
    AUDIO_CODEC_ADPCM_IMA, AudioFrameHeader, AudioStartRequest, AudioStartResponse, ControlMessage,
    ControlProtocol, Crc32, DISPLAY_PROTOCOL_V2_HOST_MODE, FILE_CHUNK_SIZE, FileRequest,
    FileResponse, INPUT_PROTOCOL_V2_SCANCODE, MAX_CHAT_BYTES, MAX_CLIPBOARD_BYTES, MAX_FILE_PATH_DEPTH, PlatformOs,
    RemoteDisplayModeInfo, RemoteFileEntry, read_control_frame, read_frame, sanitize_relative_path,
    write_audio_frame, write_control_frame, write_frame,
};
use meshdesk_transport::{
    format_ticket,
    identity::short_node_code,
    path::{ActivePathKind, inspect_active_path},
    storage::{StorageGovernance, StoragePolicy},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc as tokio_mpsc;
use tracing::{debug, error, info, warn};

use self::access_gate::{AccessDenial, AccessGate, VideoSessionPermit};
use self::session_guard::{
    DEFAULT_CONTROL_IDLE_TIMEOUT, PipelineExitWatcher, SessionTermination, pipeline_exit_channel,
    wait_control_or_terminate,
};
use self::video_pipeline::{InputCommand, VideoPipeline, VideoPipelineParams};

/// 本机被控端服务运行参数（支持通过桌面控制台实时热更新）。
#[derive(Debug, Clone)]
pub struct HostRuntimeConfig {
    pub unattended_access: bool,
    pub allow_peers: Arc<HashSet<EndpointId>>,
    pub access_token: Option<Arc<String>>,
    pub transfer_dir: Arc<PathBuf>,
    pub enable_file_transfer: bool,
    pub max_upload_file_mb: u64,
    pub max_transfer_dir_mb: u64,
    pub allow_input: bool,
    pub enable_clipboard: bool,
    pub enable_audio: bool,
    pub default_monitor: usize,
    pub default_bitrate_kbps: u32,
    pub codec_backend: Option<String>,
}

/// 在给定 `iroh::Endpoint` 上挂载全套被控服务（桌面视频/控制 + 独立文件传输 + 独立实时音频）。
pub fn spawn_host_router(endpoint: Endpoint, cfg: Arc<RwLock<HostRuntimeConfig>>) -> Router {
    spawn_host_router_with_bridge(endpoint, cfg, None)
}

/// 挂载全套被控服务并附带桌面 UI 审批与双向聊天桥接。
pub fn spawn_host_router_with_bridge(endpoint: Endpoint, cfg: Arc<RwLock<HostRuntimeConfig>>, ui_bridge: Option<HostUiBridge>) -> Router {
    let gate = AccessGate::new(cfg);
    let session_v2 = SessionHandler { gate: gate.clone(), protocol: ControlProtocol::V2Binary, ui_bridge: ui_bridge.clone() };
    let session_v1 = SessionHandler { gate: gate.clone(), protocol: ControlProtocol::V1Json, ui_bridge };
    let file_handler = FileTransferHandler { gate: gate.clone() };
    let audio_handler = AudioHandler { gate };
    Router::builder(endpoint)
        .accept(ALPN_V2, session_v2)
        .accept(ALPN, session_v1.clone())
        .accept(ALPN_LEGACY, session_v1)
        .accept(ALPN_FILE, file_handler.clone())
        .accept(ALPN_FILE_LEGACY, file_handler)
        .accept(ALPN_AUDIO, audio_handler.clone())
        .accept(ALPN_AUDIO_LEGACY, audio_handler)
        .spawn()
}

/// 打印本机被控服务就绪信息（包含固定 EndpointId 与 Ticket）。
pub fn print_host_banner(
    endpoint: &Endpoint,
    relay_url: Option<&RelayUrl>,
    cfg: &HostRuntimeConfig,
    mode_label: &str,
) {
    let endpoint_id = endpoint.id();
    let ticket = format_ticket(endpoint);

    println!("============================================================");
    println!(
        "meshdesk ready [{mode_label}] ({}/{})",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("Node Code   : {}", short_node_code(&endpoint_id.to_string()));
    println!("Endpoint ID : {endpoint_id}");
    if let Some(relay) = relay_url {
        println!("Custom Relay: {relay}");
    } else {
        println!("Relay Mode  : default (n0 public)");
    }
    if cfg.allow_peers.is_empty() {
        println!("Allowlist   : open (use --allow-peer <ID> or MeshDesk Desktop UI to restrict)");
    } else {
        println!("Allowlist   : {} peer(s)", cfg.allow_peers.len());
    }
    println!(
        "Access Token: {}",
        if cfg.access_token.is_some() {
            "enabled"
        } else {
            "disabled (use --access-token or MeshDesk Desktop UI to require passphrase)"
        }
    );
    println!(
        "File Share  : {} (dir: {})",
        if cfg.enable_file_transfer {
            "enabled"
        } else {
            "disabled"
        },
        cfg.transfer_dir.display()
    );
    println!(
        "Host Caps   : input={} | clipboard={} | audio={} | monitor={} | max_bitrate={}kbps",
        cfg.allow_input,
        cfg.enable_clipboard,
        cfg.enable_audio,
        cfg.default_monitor,
        cfg.default_bitrate_kbps
    );
    println!("Ticket      : {ticket}");
    println!("============================================================");
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

fn permission_denied(denial: &AccessDenial) -> AcceptError {
    AcceptError::from_err(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        denial.message(),
    ))
}

const MAX_LISTED_FILES: usize = 4096;

/// 将已通过 `sanitize_relative_path` 校验的 POSIX 相对路径安全拼接到共享根目录，
/// 并逐段拒绝符号链接及校验 canonical 根边界，防止通过共享目录内符号链接逃逸读写任意文件。
fn resolve_safe_transfer_path(
    root: &Path,
    safe_rel: &str,
    must_exist: bool,
) -> Result<PathBuf, String> {
    let canon_root = std::fs::canonicalize(root)
        .map_err(|e| format!("transfer root unavailable: {e}"))?;

    let mut cur = canon_root.clone();
    for seg in safe_rel.split('/') {
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!("symbolic link rejected in transfer path: '{safe_rel}'"));
                }
                let canon_cur = std::fs::canonicalize(&cur)
                    .map_err(|e| format!("failed to resolve '{safe_rel}': {e}"))?;
                if !canon_cur.starts_with(&canon_root) {
                    return Err(format!("path escapes shared directory boundary: '{safe_rel}'"));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if must_exist {
                    return Err(format!("file not found: '{safe_rel}'"));
                }
            }
            Err(err) => {
                return Err(format!("cannot inspect '{safe_rel}': {err}"));
            }
        }
    }

    Ok(cur)
}

fn part_path_for(final_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.meshdesk.part", final_path.display()))
}

async fn replace_file_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    if let Err(err) = tokio::fs::rename(src, dst).await {
        if dst.exists() && tokio::fs::remove_file(dst).await.is_ok() {
            return tokio::fs::rename(src, dst).await;
        }
        return Err(err);
    }
    #[cfg(not(windows))]
    tokio::fs::rename(src, dst).await?;
    Ok(())
}

async fn collect_shared_files(
    root: &Path,
    recursive: bool,
) -> std::io::Result<Vec<RemoteFileEntry>> {
    let mut files = Vec::new();
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root.to_path_buf(), String::new(), 0)];

    while let Some((dir_path, prefix, depth)) = stack.pop() {
        let mut rd = tokio::fs::read_dir(&dir_path).await?;
        while let Ok(Some(entry)) = rd.next_entry().await {
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".meshdesk.part") {
                continue;
            }
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if ft.is_file() {
                if let Ok(meta) = entry.metadata().await {
                    files.push(RemoteFileEntry {
                        name: rel,
                        size: meta.len(),
                    });
                    if files.len() >= MAX_LISTED_FILES {
                        files.sort_by(|a, b| a.name.cmp(&b.name));
                        return Ok(files);
                    }
                }
            } else if recursive && ft.is_dir() && depth < MAX_FILE_PATH_DEPTH {
                stack.push((entry.path(), rel, depth + 1));
            }
        }
    }

    files.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(files)
}

#[derive(Debug, Clone)]
struct SessionHandler {
    gate: AccessGate,
    protocol: ControlProtocol,
    ui_bridge: Option<HostUiBridge>,
}

impl ProtocolHandler for SessionHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer_id = connection.remote_id();
        if let Err(denial) = self.gate.check_peer(peer_id) {
            warn!(%peer_id, reason = denial.message(), "rejected unauthorized peer at session accept");
            return Err(permission_denied(&denial));
        }
        let initial_path = inspect_active_path(&connection);
        let protocol = self.protocol;
        info!(%peer_id, ?protocol, path = %initial_path, "remote peer connected to local host service");

        let (mut send, mut recv) = connection.accept_bi().await?;
        let mut last_kind = initial_path.kind;

        let (ctrl_tx, mut ctrl_rx) = tokio_mpsc::channel::<ControlMessage>(128);
        let send_task = tokio::spawn(async move {
            while let Some(msg) = ctrl_rx.recv().await {
                if let Err(err) = write_control_frame(protocol, &mut send, &msg).await {
                    debug!(%err, "host control stream write failed");
                    break;
                }
            }
            let _ = send.finish();
        });

        let clipboard_stop = Arc::new(AtomicBool::new(false));
        let clipboard_state = ClipboardState::shared();
        let mut clipboard_enabled = false;
        let mut clipboard_started = false;
        let mut video_permit: Option<VideoSessionPermit> = None;
        let mut preempt_notify: Option<Arc<tokio::sync::Notify>> = None;
        let mut pipeline_exit: Option<PipelineExitWatcher> = None;
        let mut pipeline: Option<VideoPipeline> = None;
        let mut input_tx: Option<mpsc::SyncSender<InputCommand>> = None;
        let mut datagram_task: Option<tokio::task::JoinHandle<()>> = None;
        let kick_notify = Arc::new(tokio::sync::Notify::new());
        let mut rejected = false;
        let mut termination: Option<SessionTermination> = None;

        loop {
            let closed_fut = async { connection.closed().await.to_string() };
            let msg = match wait_control_or_terminate(
                read_control_frame(protocol, &mut recv), closed_fut, kick_notify.as_ref(),
                preempt_notify.as_deref(), pipeline_exit.as_mut(), DEFAULT_CONTROL_IDLE_TIMEOUT,
            ).await {
                Ok(m) => m,
                Err(term) => { info!(%peer_id, ?term, "host session loop terminating"); termination = Some(term); break; }
            };

            let path = inspect_active_path(&connection);
            if path.kind != last_kind {
                info!(%peer_id, from = %last_kind, to = %path.kind, detail = %path, "transport path changed");
                if path.kind == ActivePathKind::Direct { info!(%peer_id, "hole punch succeeded: video/control now flow DIRECT P2P"); }
                last_kind = path.kind;
            }

            match msg {
                ControlMessage::Ping { seq, sent_at_us, payload } => {
                    if let Err(denial) = self.gate.check_peer(peer_id) {
                        warn!(%peer_id, reason = denial.message(), "rejected Ping from unauthorized peer");
                        let _ = ctrl_tx.send(ControlMessage::AuthFailed { reason: denial.message().to_string() }).await;
                        rejected = true;
                        break;
                    }
                    let _ = ctrl_tx.send(ControlMessage::Pong { seq, sent_at_us, payload, host_note: format!("host_path={path}") }).await;
                }
                ControlMessage::StartStream {
                    max_width,
                    fps,
                    bitrate_kbps,
                    monitor_index,
                    access_token,
                    color_bt709_full,
                    video_caps,
                } => {
                    if let Some(active) = &pipeline {
                        active.request_keyframe();
                        continue;
                    }

                    let permit = match ui_bridge::authorize_or_prompt_video_session(&self.gate, self.ui_bridge.as_ref(), peer_id, access_token.as_deref()).await {
                        Ok(p) => p,
                        Err(reason) => {
                            warn!(%peer_id, %reason, "rejected StartStream");
                            let _ = ctrl_tx.send(ControlMessage::AuthFailed { reason }).await;
                            rejected = true;
                            break;
                        }
                    };
                    let snap = permit.config.clone();
                    clipboard_enabled = snap.enable_clipboard;
                    preempt_notify = Some(permit.preempt_notify());
                    video_permit = Some(permit);
                    if let Some(b) = &self.ui_bridge {
                        b.register_active_session(peer_id.to_string(), ctrl_tx.clone(), Arc::clone(&kick_notify));
                    }

                    if snap.enable_clipboard && !clipboard_started {
                        clipboard_started = true;
                        let clip_stop = Arc::clone(&clipboard_stop);
                        let clip_state = Arc::clone(&clipboard_state);
                        let clip_tx = ctrl_tx.clone();
                        std::thread::Builder::new()
                            .name("meshdesk-host-clipboard".to_string())
                            .spawn(move || {
                                let mut clipboard = match Clipboard::new() {
                                    Ok(c) => c,
                                    Err(err) => {
                                        warn!(%err, "host clipboard unavailable");
                                        return;
                                    }
                                };
                                while !clip_stop.load(Ordering::Relaxed) {
                                    if let Some(text) = clip_state.poll_local_change(&mut clipboard)
                                    {
                                        let _ = clip_tx
                                            .try_send(ControlMessage::ClipboardText { text });
                                    }
                                    std::thread::sleep(Duration::from_millis(400));
                                }
                            })
                            .ok();
                    }

                    let layout = match VideoPipeline::probe_initial_layout(&VideoPipelineParams {
                        max_width,
                        fps,
                        bitrate_kbps,
                        monitor_index,
                        default_monitor: snap.default_monitor,
                        default_bitrate_kbps: snap.default_bitrate_kbps,
                        color_bt709_full,
                        codec_backend: CodecBackendPreference::resolve(snap.codec_backend.as_deref()),
                        client_video_caps: video_caps,
                    }) {
                        Ok(l) => l,
                        Err(err) => {
                            error!(%peer_id, %err, "failed to prepare host monitor layout");
                            let _ = ctrl_tx
                                .send(ControlMessage::AuthFailed {
                                    reason: format!("被控端画面采集初始化失败：{err}"),
                                })
                                .await;
                            rejected = true;
                            break;
                        }
                    };

                    info!(
                        %peer_id,
                        monitor = layout.monitor_index,
                        mon_count = layout.monitor_count,
                        screen_w = layout.screen_width,
                        screen_h = layout.screen_height,
                        capture_w = layout.capture_width,
                        capture_h = layout.capture_height,
                        enc_w = layout.enc_width,
                        enc_h = layout.enc_height,
                        fps = layout.fps,
                        bitrate_kbps = layout.bitrate_kbps,
                        color_space = ?layout.color_space,
                        codec_pref = layout.codec_backend.as_str(),
                        "starting adaptive screen stream"
                    );

                    let available_modes = list_usable_display_modes(layout.monitor_bounds)
                        .into_iter()
                        .map(|m| RemoteDisplayModeInfo {
                            width: m.logical_width.min(u16::MAX as u32) as u16,
                            height: m.logical_height.min(u16::MAX as u32) as u16,
                            refresh_hz: (m.refresh_hz_x100 / 100).min(u16::MAX as u32) as u16,
                            hidpi: m.is_hidpi,
                        })
                        .collect();
                    let _ = ctrl_tx
                        .send(ControlMessage::StreamInfo {
                            width: layout.enc_width,
                            height: layout.enc_height,
                            fps: layout.fps,
                            codec: "h264".to_string(),
                            screen_width: layout.screen_width,
                            screen_height: layout.screen_height,
                            capture_width: layout.capture_width,
                            capture_height: layout.capture_height,
                            monitor_index: layout.monitor_index,
                            monitor_count: layout.monitor_count,
                            host_os: PlatformOs::current(),
                            input_protocol_version: INPUT_PROTOCOL_V2_SCANCODE,
                            display_protocol_version: DISPLAY_PROTOCOL_V2_HOST_MODE,
                            available_modes,
                            encoder_backend: String::new(),
                            video_caps: layout.negotiated_video_caps,
                        })
                        .await;

                    let capture_wake = Arc::new(datagram::CaptureWakeSignal::new());
                    if snap.allow_input {
                        let (tx, rx) = mpsc::sync_channel::<InputCommand>(256);
                        datagram_task = Some(datagram::spawn_datagram_input_loop(
                            connection.clone(),
                            tx.clone(),
                            Arc::clone(&clipboard_stop),
                            Arc::clone(&capture_wake),
                        ));
                        input_tx = Some(tx);
                        datagram::spawn_input_injector_thread(layout.monitor_bounds, rx);
                    }

                    let (exit_sig, exit_watch) = pipeline_exit_channel();
                    pipeline_exit = Some(exit_watch);
                    pipeline = Some(VideoPipeline::start(
                        layout,
                        connection.clone(),
                        ctrl_tx.clone(),
                        input_tx.clone(),
                        capture_wake,
                        exit_sig,
                    ));
                }
                ControlMessage::StreamFeedback {
                    rtt_ms,
                    decoded_fps,
                    dropped_frames,
                    direct,
                } => {
                    if let Some(active) = pipeline.as_mut() {
                        active.on_feedback(rtt_ms, decoded_fps, dropped_frames, direct);
                    }
                }
                ControlMessage::SwitchMonitor { monitor_index } => {
                    if let Some(active) = &pipeline {
                        active.switch_monitor(monitor_index);
                    }
                }
                ControlMessage::SetViewport {
                    logical_width,
                    logical_height,
                    scale_factor_x100,
                    encode_max_width,
                    request_host_mode_match,
                } => {
                    if let Some(active) = pipeline.as_mut() {
                        active.apply_viewport(
                            logical_width,
                            logical_height,
                            scale_factor_x100,
                            encode_max_width,
                            request_host_mode_match,
                        );
                    }
                }
                ControlMessage::RestoreHostDisplay => { if let Some(active) = &pipeline { active.restore_host_display(); } }
                ControlMessage::SetVirtualDisplay { enabled, width, height, refresh_hz, exclusive } => {
                    if let Some(active) = &pipeline { active.set_virtual_display(enabled, width, height, refresh_hz, exclusive); }
                }
                ControlMessage::SetChromaMode { mode } => { if let Some(active) = &pipeline { active.set_chroma_mode(mode); } }
                ControlMessage::RequestKeyframe => { if let Some(active) = &pipeline { active.request_keyframe(); } }
                ControlMessage::WakeHost => {
                    info!(%peer_id, "wake & capture refresh requested by client");
                    meshdesk_media::power::wake_display_now();
                    if let Some(active) = &pipeline { active.request_wake(); }
                }
                ControlMessage::SendSas => {
                    if pipeline.is_some() && input_tx.is_some() {
                        info!(%peer_id, "SendSAS (Ctrl+Alt+Del) requested by client");
                        if let Err(err) = meshdesk_media::power::send_secure_attention_sequence() {
                            warn!(%peer_id, %err, "SendSAS failed");
                        }
                    }
                }
                ControlMessage::ClipboardText { text } => {
                    if pipeline.is_some()
                        && clipboard_enabled
                        && text.len() <= MAX_CLIPBOARD_BYTES
                        && let Err(err) = clipboard_state.apply_remote_text(text)
                    {
                        debug!(%err, "failed to apply remote clipboard text");
                    }
                }
                ControlMessage::ChatText { text } => {
                    if pipeline.is_some() && !text.trim().is_empty() && text.len() <= MAX_CHAT_BYTES {
                        info!(%peer_id, len = text.len(), "received session chat text from peer");
                        if let Some(b) = &self.ui_bridge { b.notify_chat_received(peer_id.to_string(), text); }
                    }
                }
                ControlMessage::Input(ev) => {
                    if let Some(active) = &pipeline && let Some(tx) = &input_tx {
                        meshdesk_media::power::wake_display_throttled(5000);
                        active.notify_input_activity();
                        let _ = tx.try_send(InputCommand::Event(ev));
                    }
                }
                ControlMessage::Pong { .. }
                | ControlMessage::StreamInfo { .. }
                | ControlMessage::AuthFailed { .. }
                | ControlMessage::HostStatus { .. }
                | ControlMessage::CursorUpdate { .. } => {
                    debug!(%peer_id, "ignoring client-bound message on host");
                }
            }
        }

        if let Some(b) = &self.ui_bridge { b.unregister_active_session(&peer_id.to_string()); }
        clipboard_stop.store(true, Ordering::Relaxed);
        if let Some(dt) = datagram_task.take() { dt.abort(); }
        let should_flush = rejected || termination.as_ref().is_some_and(SessionTermination::should_wait_flush);
        if let Some(reason) = termination.as_ref().and_then(SessionTermination::client_notice) {
            let _ = ctrl_tx.try_send(ControlMessage::AuthFailed { reason });
        }
        // 优先终止管线并立即释放并发会话锁，确保快速重连/同端抢占在 < 50ms 内拿到槽位
        drop(pipeline);
        drop(video_permit);
        drop(input_tx);
        drop(ctrl_tx);
        let _ = tokio::time::timeout(Duration::from_millis(300), send_task).await;
        if should_flush {
            let _ = tokio::time::timeout(Duration::from_millis(250), connection.closed()).await;
        }
        if connection.close_reason().is_none() {
            connection.close(0u32.into(), b"host session ended");
        }
        info!(%peer_id, ?termination, "host session ended");
        Ok(())
    }
}

/// 独立 QUIC 文件传输协议处理器（ALPN = `/meshdesk/file/v1`）。
#[derive(Debug, Clone)]
struct FileTransferHandler {
    gate: AccessGate,
}

impl ProtocolHandler for FileTransferHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer_id = connection.remote_id();
        if let Err(denial) = self.gate.check_peer(peer_id) {
            warn!(%peer_id, "rejected unauthorized file transfer peer");
            return Err(permission_denied(&denial));
        }

        let (mut send, mut recv) = connection.accept_bi().await?;
        let req = match read_frame::<_, FileRequest>(&mut recv).await {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(()),
            Err(err) => {
                warn!(%peer_id, %err, "invalid file transfer request");
                return Ok(());
            }
        };

        let (provided_token, is_push) = match &req {
            FileRequest::Push { access_token, .. } => (access_token.as_deref(), true),
            FileRequest::Pull { access_token, .. } | FileRequest::List { access_token, .. } => {
                (access_token.as_deref(), false)
            }
        };
        let permit = match self.gate.authorize_file_op(peer_id, provided_token, is_push) {
            Ok(p) => p,
            Err(denial) => {
                warn!(%peer_id, reason = denial.message(), "rejected file transfer");
                let _ = write_frame(
                    &mut send,
                    &FileResponse::Error {
                        message: denial.message().to_string(),
                    },
                )
                .await;
                let _ = send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
                return Ok(());
            }
        };
        let snap = permit.config.clone();

        match req {
            FileRequest::List { recursive, .. } => {
                if let Err(err) = tokio::fs::create_dir_all(snap.transfer_dir.as_ref()).await {
                    let _ = write_frame(
                        &mut send,
                        &FileResponse::Error {
                            message: format!("failed to prepare transfer dir: {err}"),
                        },
                    )
                    .await;
                } else {
                    match collect_shared_files(snap.transfer_dir.as_ref(), recursive).await {
                        Ok(files) => {
                            let _ = write_frame(
                                &mut send,
                                &FileResponse::ListResult {
                                    dir: snap.transfer_dir.display().to_string(),
                                    files,
                                },
                            )
                            .await;
                        }
                        Err(err) => {
                            let _ = write_frame(
                                &mut send,
                                &FileResponse::Error {
                                    message: format!("failed to read transfer dir: {err}"),
                                },
                            )
                            .await;
                        }
                    }
                }
            }
            FileRequest::Push {
                filename,
                size,
                resume,
                ..
            } => {
                let safe_name = match sanitize_relative_path(&filename) {
                    Ok(n) => n,
                    Err(msg) => {
                        let _ = write_frame(&mut send, &FileResponse::Error { message: msg }).await;
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed())
                            .await;
                        return Ok(());
                    }
                };

                if let Err(err) = tokio::fs::create_dir_all(snap.transfer_dir.as_ref()).await {
                    let _ = write_frame(
                        &mut send,
                        &FileResponse::Error {
                            message: format!("failed to prepare transfer dir: {err}"),
                        },
                    )
                    .await;
                    let _ = send.finish();
                    let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
                    return Ok(());
                }
                let final_path = match resolve_safe_transfer_path(
                    snap.transfer_dir.as_ref(),
                    &safe_name,
                    false,
                ) {
                    Ok(p) => p,
                    Err(msg) => {
                        let _ = write_frame(&mut send, &FileResponse::Error { message: msg }).await;
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed())
                            .await;
                        return Ok(());
                    }
                };
                let part_path = part_path_for(&final_path);
                if let Ok(meta) = tokio::fs::symlink_metadata(&part_path).await
                    && meta.file_type().is_symlink()
                {
                    let _ = write_frame(
                        &mut send,
                        &FileResponse::Error {
                            message: "symbolic link rejected for staging file".to_string(),
                        },
                    )
                    .await;
                    let _ = send.finish();
                    let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
                    return Ok(());
                }
                let resume_offset = if resume {
                    match tokio::fs::symlink_metadata(&part_path).await {
                        Ok(meta) if meta.is_file() && meta.len() > 0 && meta.len() < size => {
                            meta.len()
                        }
                        _ => 0,
                    }
                } else {
                    0
                };

                let storage = StorageGovernance::new(StoragePolicy::for_shared_dir(
                    snap.transfer_dir.as_ref().clone(),
                    snap.max_upload_file_mb,
                    snap.max_transfer_dir_mb,
                ));
                let max_file_bytes = snap.max_upload_file_mb.max(1) * 1024 * 1024;
                if size > max_file_bytes {
                    let _ = write_frame(
                        &mut send,
                        &FileResponse::Error {
                            message: format!(
                                "file size ({size} bytes) exceeds limit of {} MiB",
                                snap.max_upload_file_mb.max(1)
                            ),
                        },
                    )
                    .await;
                    let _ = send.finish();
                    let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
                    return Ok(());
                }
                if let Err(message) = storage.check_upload_quota(size.saturating_sub(resume_offset)) {
                    let _ = write_frame(&mut send, &FileResponse::Error { message }).await;
                    let _ = send.finish();
                    let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
                    return Ok(());
                }

                if let Some(parent) = final_path.parent()
                    && let Err(err) = tokio::fs::create_dir_all(parent).await
                {
                    let _ = write_frame(
                        &mut send,
                        &FileResponse::Error {
                            message: format!("failed to create transfer dir: {err}"),
                        },
                    )
                    .await;
                    let _ = send.finish();
                    let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
                    return Ok(());
                }

                let open_res = if resume_offset > 0 {
                    tokio::fs::OpenOptions::new()
                        .write(true)
                        .append(true)
                        .open(&part_path)
                        .await
                } else {
                    tokio::fs::File::create(&part_path).await
                };
                let mut file = match open_res {
                    Ok(f) => f,
                    Err(err) => {
                        let _ = write_frame(
                            &mut send,
                            &FileResponse::Error {
                                message: format!("failed to open staging file: {err}"),
                            },
                        )
                        .await;
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed())
                            .await;
                        return Ok(());
                    }
                };

                let ready_frame = if resume_offset > 0 {
                    FileResponse::ResumeReady {
                        offset: resume_offset,
                    }
                } else {
                    FileResponse::Ready
                };
                if write_frame(&mut send, &ready_frame).await.is_err() {
                    if resume_offset == 0 {
                        let _ = tokio::fs::remove_file(&part_path).await;
                    }
                    return Ok(());
                }

                info!(
                    %peer_id,
                    file = %safe_name,
                    size,
                    resume_offset,
                    "receiving file from peer"
                );
                let mut buf = vec![0u8; FILE_CHUNK_SIZE];
                let mut remaining = size.saturating_sub(resume_offset);
                let mut received = 0u64;
                let mut hasher = Crc32::new();
                let mut transfer_err: Option<String> = None;
                let mut disk_err = false;

                while remaining > 0 {
                    let to_read = (remaining as usize).min(buf.len());
                    match recv.read(&mut buf[..to_read]).await {
                        Ok(Some(n)) if n > 0 => {
                            if let Err(err) = file.write_all(&buf[..n]).await {
                                disk_err = true;
                                transfer_err = Some(format!("disk write error: {err}"));
                                break;
                            }
                            hasher.update(&buf[..n]);
                            received += n as u64;
                            remaining -= n as u64;
                        }
                        Ok(_) => {
                            transfer_err = Some(format!(
                                "unexpected EOF after {}/{size} bytes",
                                resume_offset + received
                            ));
                            break;
                        }
                        Err(err) => {
                            transfer_err = Some(format!("stream read error: {err}"));
                            break;
                        }
                    }
                }

                if let Some(msg) = transfer_err {
                    let _ = file.flush().await;
                    drop(file);
                    if disk_err || !resume || (resume_offset + received) == 0 {
                        let _ = tokio::fs::remove_file(&part_path).await;
                    }
                    warn!(%peer_id, file = %safe_name, %msg, "file upload interrupted");
                    let _ = write_frame(&mut send, &FileResponse::Error { message: msg }).await;
                } else {
                    let _ = file.flush().await;
                    drop(file);
                    if let Err(err) = replace_file_atomic(&part_path, &final_path).await {
                        let _ = tokio::fs::remove_file(&part_path).await;
                        let _ = write_frame(
                            &mut send,
                            &FileResponse::Error {
                                message: format!("failed to finalize file: {err}"),
                            },
                        )
                        .await;
                    } else {
                        let crc = hasher.finalize();
                        info!(
                            %peer_id,
                            path = %final_path.display(),
                            bytes = received,
                            resume_offset,
                            crc32 = format!("{crc:08x}"),
                            "file upload complete"
                        );
                        let _ = write_frame(
                            &mut send,
                            &FileResponse::Done {
                                bytes: received,
                                crc32: crc,
                                saved_name: Some(safe_name),
                            },
                        )
                        .await;
                    }
                }
            }
            FileRequest::Pull {
                filename,
                offset,
                ..
            } => {
                let safe_name = match sanitize_relative_path(&filename) {
                    Ok(n) => n,
                    Err(msg) => {
                        let _ = write_frame(&mut send, &FileResponse::Error { message: msg }).await;
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed())
                            .await;
                        return Ok(());
                    }
                };
                if let Err(err) = tokio::fs::create_dir_all(snap.transfer_dir.as_ref()).await {
                    let _ = write_frame(&mut send, &FileResponse::Error { message: format!("failed to prepare transfer dir: {err}") }).await;
                    let _ = send.finish();
                    let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
                    return Ok(());
                }
                let target_path = match resolve_safe_transfer_path(
                    snap.transfer_dir.as_ref(),
                    &safe_name,
                    true,
                ) {
                    Ok(p) => p,
                    Err(msg) => {
                        let _ = write_frame(&mut send, &FileResponse::Error { message: msg }).await;
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed())
                            .await;
                        return Ok(());
                    }
                };
                let mut file = match tokio::fs::File::open(&target_path).await {
                    Ok(f) => f,
                    Err(err) => {
                        let _ = write_frame(
                            &mut send,
                            &FileResponse::Error {
                                message: format!("cannot open '{safe_name}': {err}"),
                            },
                        )
                        .await;
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed())
                            .await;
                        return Ok(());
                    }
                };
                let size = match file.metadata().await {
                    Ok(meta) if meta.is_file() => meta.len(),
                    Ok(_) => {
                        let _ = write_frame(
                            &mut send,
                            &FileResponse::Error {
                                message: format!("'{safe_name}' is not a regular file"),
                            },
                        )
                        .await;
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed())
                            .await;
                        return Ok(());
                    }
                    Err(err) => {
                        let _ = write_frame(
                            &mut send,
                            &FileResponse::Error {
                                message: format!("failed to stat '{safe_name}': {err}"),
                            },
                        )
                        .await;
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed())
                            .await;
                        return Ok(());
                    }
                };

                let effective_offset = offset.min(size);
                if effective_offset > 0
                    && let Err(err) = file.seek(std::io::SeekFrom::Start(effective_offset)).await
                {
                    let _ = write_frame(
                        &mut send,
                        &FileResponse::Error {
                            message: format!("failed to seek '{safe_name}': {err}"),
                        },
                    )
                    .await;
                    let _ = send.finish();
                    let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
                    return Ok(());
                }

                info!(
                    %peer_id,
                    file = %safe_name,
                    size,
                    offset = effective_offset,
                    "sending file to peer"
                );
                if write_frame(
                    &mut send,
                    &FileResponse::FileMeta {
                        filename: safe_name.clone(),
                        size,
                        offset: effective_offset,
                    },
                )
                .await
                .is_err()
                {
                    return Ok(());
                }

                let mut buf = vec![0u8; FILE_CHUNK_SIZE];
                let mut sent = 0u64;
                let mut hasher = Crc32::new();

                loop {
                    match file.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            if send.write_all(&buf[..n]).await.is_err() {
                                return Ok(());
                            }
                            hasher.update(&buf[..n]);
                            sent += n as u64;
                        }
                        Err(err) => {
                            warn!(%peer_id, file = %safe_name, %err, "disk read error during pull");
                            return Ok(());
                        }
                    }
                }

                let crc = hasher.finalize();
                let _ = write_frame(
                    &mut send,
                    &FileResponse::Done {
                        bytes: sent,
                        crc32: crc,
                        saved_name: None,
                    },
                )
                .await;
                info!(
                    %peer_id,
                    file = %safe_name,
                    bytes = sent,
                    offset = effective_offset,
                    crc32 = format!("{crc:08x}"),
                    "file download served"
                );
            }
        }

        let _ = send.finish();
        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
        Ok(())
    }
}

/// 独立 QUIC 实时音频流协议处理器（ALPN = `/meshdesk/audio/v1`）。
#[derive(Debug, Clone)]
struct AudioHandler {
    gate: AccessGate,
}

impl ProtocolHandler for AudioHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer_id = connection.remote_id();
        if let Err(denial) = self.gate.check_peer(peer_id) {
            warn!(%peer_id, "rejected unauthorized audio peer");
            return Err(permission_denied(&denial));
        }

        let (mut send, mut recv) = connection.accept_bi().await?;
        let req = match read_frame::<_, AudioStartRequest>(&mut recv).await {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(()),
            Err(err) => {
                warn!(%peer_id, %err, "invalid audio start request");
                return Ok(());
            }
        };

        if let Err(denial) = self
            .gate
            .authorize_audio_session(peer_id, req.access_token.as_deref())
        {
            warn!(%peer_id, reason = denial.message(), "rejected audio stream");
            let _ = write_frame(
                &mut send,
                &AudioStartResponse::Error {
                    message: denial.message().to_string(),
                },
            )
            .await;
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
            return Ok(());
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let (sample_rate, pkt_rx) = match spawn_audio_capture_thread(Arc::clone(&stop_flag)) {
            Ok(v) => v,
            Err(err) => {
                warn!(%peer_id, %err, "host audio capture unavailable");
                let _ = write_frame(
                    &mut send,
                    &AudioStartResponse::Error {
                        message: format!("host audio capture unavailable: {err}"),
                    },
                )
                .await;
                let _ = send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
                return Ok(());
            }
        };

        if write_frame(
            &mut send,
            &AudioStartResponse::Ready {
                sample_rate,
                channels: 1,
                codec: AUDIO_CODEC_ADPCM_IMA,
            },
        )
        .await
        .is_err()
        {
            stop_flag.store(true, Ordering::Relaxed);
            return Ok(());
        }
        let _ = send.finish();

        let (async_tx, mut async_rx) = tokio_mpsc::channel::<EncodedAudioPacket>(32);
        let pump_stop = Arc::clone(&stop_flag);
        tokio::task::spawn_blocking(move || {
            while !pump_stop.load(Ordering::Relaxed) {
                match pkt_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(pkt) => {
                        if async_tx.try_send(pkt).is_err() && async_tx.is_closed() {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        info!(%peer_id, sample_rate, "streaming live audio to peer");
        let mut seq = 1u64;
        loop {
            tokio::select! {
                _ = connection.closed() => break,
                maybe_pkt = async_rx.recv() => {
                    let Some(pkt) = maybe_pkt else { break; };
                    let header = AudioFrameHeader {
                        seq,
                        pts_us: now_us(),
                        sample_rate: pkt.sample_rate,
                        channels: pkt.channels,
                        codec: pkt.codec,
                        payload_len: pkt.payload.len() as u16,
                    };
                    match connection.open_uni().await {
                        Ok(mut uni) => {
                            if write_audio_frame(&mut uni, &header, &pkt.payload).await.is_err() {
                                break;
                            }
                            let _ = uni.finish();
                            seq += 1;
                        }
                        Err(_) => break,
                    }
                }
            }
        }

        stop_flag.store(true, Ordering::Relaxed);
        info!(%peer_id, "audio stream session ended");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_safe_transfer_path_allows_normal_and_blocks_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "meshdesk-symlink-test-{}",
            std::process::id()
        ));
        let root = base.join("shared");
        let outside = base.join("outside");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("ok.txt"), b"ok").unwrap();
        std::fs::write(outside.join("secret.txt"), b"secret").unwrap();

        assert!(resolve_safe_transfer_path(&root, "ok.txt", true).is_ok());
        assert!(resolve_safe_transfer_path(&root, "nested/new.txt", false).is_ok());
        assert!(resolve_safe_transfer_path(&root, "missing.txt", true).is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("link.txt")).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("escape_dir")).unwrap();
            assert!(resolve_safe_transfer_path(&root, "link.txt", true).is_err());
            assert!(resolve_safe_transfer_path(&root, "link.txt", false).is_err());
            assert!(resolve_safe_transfer_path(&root, "escape_dir/secret.txt", true).is_err());
            assert!(resolve_safe_transfer_path(&root, "escape_dir/pwn.txt", false).is_err());
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
