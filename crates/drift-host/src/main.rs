use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use arboard::Clipboard;
use bytes::Bytes;
use clap::Parser;
use drift_media::{
    abr::AdaptiveController,
    audio::{EncodedAudioPacket, spawn_audio_capture_thread},
    capture::ScreenCapturer,
    clipboard::ClipboardState,
    codec::H264Encoder,
    convert::compute_target_dims,
    freshness::FreshnessSlot,
    input::InputInjector,
};
use drift_proto::{
    ALPN, ALPN_AUDIO, ALPN_FILE, AUDIO_CODEC_ADPCM_IMA, AudioFrameHeader, AudioStartRequest,
    AudioStartResponse, CODEC_H264, ControlMessage, Crc32, FILE_CHUNK_SIZE, FLAG_KEYFRAME,
    FileRequest, FileResponse, InputEvent, RemoteFileEntry, VideoFrameHeader, constant_time_eq,
    read_frame, write_audio_frame, write_frame, write_video_frame,
};
use drift_transport::{
    TransportConfig, bind_endpoint,
    config::load_app_config,
    format_ticket,
    identity::parse_endpoint_id,
    path::{ActivePathKind, inspect_active_path},
};
use iroh::{
    EndpointId, RelayUrl,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, Router},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc as tokio_mpsc;
use tracing::{debug, error, info, warn};

/// 被控端守护进程（Phase 4：自建 Relay P2P + ABR + 多屏切换 + 双向剪贴板 + 独立文件传输 + 访问口令）
#[derive(Debug, Parser)]
#[command(name = "drift-host", version)]
struct Args {
    /// 可选配置文件路径（不传时自动加载当前目录 ./drift.toml）
    #[arg(long)]
    config: Option<PathBuf>,

    /// 列出本机所有显示器编号与分辨率后退出
    #[arg(long, default_value_t = false)]
    list_monitors: bool,

    /// 自建 iroh-relay URL（不传时回退至 drift.toml 或默认 n0 公共网络）
    #[arg(long, env = "DRIFT_RELAY_URL")]
    relay_url: Option<RelayUrl>,

    /// 节点持久化私钥路径（固定 EndpointId，便于配置 relay 白名单）
    #[arg(long, env = "DRIFT_HOST_KEY")]
    key_path: Option<PathBuf>,

    /// 允许接入的客户端 EndpointId 白名单（可重复传入）
    #[arg(long = "allow-peer")]
    allow_peers: Vec<String>,

    /// 可选会话访问口令（配置后主控端必须提供相同口令才能查看桌面或传输文件）
    #[arg(long, env = "DRIFT_ACCESS_TOKEN")]
    access_token: Option<String>,

    /// 远控文件传输共享目录（默认 ./drift-shared，所有上传/下载均严格限制在该目录内）
    #[arg(long, env = "DRIFT_TRANSFER_DIR")]
    transfer_dir: Option<PathBuf>,

    /// 禁用独立 QUIC 文件传输服务
    #[arg(long, default_value_t = false)]
    no_file_transfer: bool,

    /// 默认采集显示器编号（0 为主屏）
    #[arg(long)]
    monitor: Option<usize>,

    /// 码率上限（kbps）
    #[arg(long)]
    bitrate_kbps: Option<u32>,

    /// 即使指定了自定义 relay，也同时开启 n0 公共发现服务
    #[arg(long, default_value_t = false)]
    enable_n0_discovery: bool,

    /// 仅观看模式：禁用远端键鼠输入注入
    #[arg(long, default_value_t = false)]
    no_input: bool,

    /// 禁用双向剪贴板同步
    #[arg(long, default_value_t = false)]
    no_clipboard: bool,

    /// 禁用实时音频采集与回传
    #[arg(long, default_value_t = false)]
    no_audio: bool,
}

struct OutgoingVideoFrame {
    header: VideoFrameHeader,
    payload: Bytes,
}

struct DynamicStreamSettings {
    bitrate_kbps: u32,
    fps: u8,
    monitor_index: usize,
    reconfigure_encoder: bool,
    switch_monitor: bool,
}

enum InputCommand {
    Event(InputEvent),
    UpdateBounds(u16, u16),
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

fn verify_access_token(expected: Option<&str>, provided: Option<&str>) -> bool {
    let Some(exp) = expected.filter(|s| !s.is_empty()) else {
        return true;
    };
    let Some(got) = provided else {
        return false;
    };
    constant_time_eq(exp.as_bytes(), got.as_bytes())
}

/// 严格校验文件名，防止路径穿越（仅允许单层文件名，禁止 `/`, `\`, `..`, 空字符）。
fn sanitize_filename(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err("invalid empty or relative filename".to_string());
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err("filename must not contain path separators".to_string());
    }
    if trimmed.len() > 255 {
        return Err("filename exceeds 255 bytes".to_string());
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, Clone)]
struct SessionHandler {
    allow_peers: Arc<HashSet<EndpointId>>,
    access_token: Option<Arc<String>>,
    allow_input: bool,
    enable_clipboard: bool,
    default_monitor: usize,
    default_bitrate_kbps: u32,
}

impl ProtocolHandler for SessionHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer_id = connection.remote_id();
        if !self.allow_peers.is_empty() && !self.allow_peers.contains(&peer_id) {
            warn!(%peer_id, "rejected unauthorized peer not in allowlist");
            return Err(AcceptError::from_err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "peer not in allowlist",
            )));
        }

        let initial_path = inspect_active_path(&connection);
        info!(%peer_id, path = %initial_path, "client connected");

        let (mut send, mut recv) = connection.accept_bi().await?;
        let mut last_kind = initial_path.kind;

        // 统一异步控制消息发送队列（供 Ping/StreamInfo/Clipboard 共享同一条控制双向流）
        let (ctrl_tx, mut ctrl_rx) = tokio_mpsc::channel::<ControlMessage>(128);
        let send_task = tokio::spawn(async move {
            while let Some(msg) = ctrl_rx.recv().await {
                if let Err(err) = write_frame(&mut send, &msg).await {
                    debug!(%err, "host control stream write failed");
                    break;
                }
            }
            let _ = send.finish();
        });

        let stop_flag = Arc::new(AtomicBool::new(false));
        let force_idr = Arc::new(AtomicBool::new(false));
        let clipboard_state = ClipboardState::shared();
        let mut stream_started = false;
        let mut input_tx: Option<mpsc::SyncSender<InputCommand>> = None;
        let mut abr: Option<AdaptiveController> = None;
        let mut stream_settings: Option<Arc<Mutex<DynamicStreamSettings>>> = None;
        let active_max_width = Arc::new(AtomicUsize::new(1280));
        let mut clipboard_started = false;

        loop {
            let msg = match read_frame::<_, ControlMessage>(&mut recv).await {
                Ok(Some(m)) => m,
                Ok(None) => {
                    info!(%peer_id, "control stream closed by client");
                    break;
                }
                Err(err) => {
                    warn!(%peer_id, %err, "control stream read error");
                    break;
                }
            };

            let path = inspect_active_path(&connection);
            if path.kind != last_kind {
                info!(
                    %peer_id,
                    from = %last_kind,
                    to = %path.kind,
                    detail = %path,
                    "transport path changed"
                );
                if path.kind == ActivePathKind::Direct {
                    info!(%peer_id, "hole punch succeeded: video/control now flow DIRECT P2P");
                }
                last_kind = path.kind;
            }

            match msg {
                ControlMessage::Ping {
                    seq,
                    sent_at_us,
                    payload,
                } => {
                    let _ = ctrl_tx
                        .send(ControlMessage::Pong {
                            seq,
                            sent_at_us,
                            payload,
                            host_note: format!("host_path={path}"),
                        })
                        .await;
                }
                ControlMessage::StartStream {
                    max_width,
                    fps,
                    bitrate_kbps,
                    monitor_index,
                    access_token,
                } => {
                    if !verify_access_token(
                        self.access_token.as_deref().map(String::as_str),
                        access_token.as_deref(),
                    ) {
                        warn!(%peer_id, "rejected StartStream: invalid or missing access token");
                        let _ = ctrl_tx
                            .send(ControlMessage::AuthFailed {
                                reason: "invalid or missing access token".to_string(),
                            })
                            .await;
                        break;
                    }

                    if stream_started {
                        force_idr.store(true, Ordering::Relaxed);
                        continue;
                    }

                    // 认证通过后再启动双向剪贴板轮询线程，防止未认证会话窃取剪贴板
                    if self.enable_clipboard && !clipboard_started {
                        clipboard_started = true;
                        let clip_stop = Arc::clone(&stop_flag);
                        let clip_state = Arc::clone(&clipboard_state);
                        let clip_tx = ctrl_tx.clone();
                        std::thread::Builder::new()
                            .name("drift-host-clipboard".to_string())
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

                    let fps = fps.clamp(5, 60);
                    let init_bitrate = if bitrate_kbps > 0 {
                        bitrate_kbps
                    } else {
                        self.default_bitrate_kbps
                    };
                    let target_monitor = if monitor_index > 0 {
                        monitor_index
                    } else {
                        self.default_monitor
                    };

                    let monitors = match ScreenCapturer::list_monitors() {
                        Ok(m) if !m.is_empty() => m,
                        Ok(_) => {
                            error!(%peer_id, "no monitors detected on host");
                            break;
                        }
                        Err(err) => {
                            error!(%peer_id, %err, "failed to enumerate monitors");
                            break;
                        }
                    };
                    let mon_count = monitors.len();
                    let mon_idx = target_monitor % mon_count;
                    let (screen_w, screen_h) = (monitors[mon_idx].width, monitors[mon_idx].height);
                    let (enc_w, enc_h) =
                        compute_target_dims(screen_w as usize, screen_h as usize, max_width as usize);
                    active_max_width.store(max_width as usize, Ordering::Relaxed);

                    info!(
                        %peer_id,
                        monitor = mon_idx,
                        mon_count,
                        screen_w,
                        screen_h,
                        enc_w,
                        enc_h,
                        fps,
                        bitrate_kbps = init_bitrate,
                        "starting adaptive screen stream"
                    );

                    let _ = ctrl_tx
                        .send(ControlMessage::StreamInfo {
                            width: enc_w as u16,
                            height: enc_h as u16,
                            fps,
                            codec: "h264".to_string(),
                            screen_width: screen_w,
                            screen_height: screen_h,
                            monitor_index: mon_idx,
                            monitor_count: mon_count,
                        })
                        .await;

                    // 启动独立键鼠注入线程
                    if self.allow_input {
                        let (tx, rx) = mpsc::sync_channel::<InputCommand>(256);
                        input_tx = Some(tx);
                        std::thread::Builder::new()
                            .name("drift-input-injector".to_string())
                            .spawn(move || {
                                let mut injector = match InputInjector::new(screen_w, screen_h) {
                                    Ok(inj) => inj,
                                    Err(err) => {
                                        warn!(%err, "input injector unavailable (check OS accessibility permissions)");
                                        return;
                                    }
                                };
                                while let Ok(cmd) = rx.recv() {
                                    match cmd {
                                        InputCommand::Event(ev) => {
                                            if let Err(err) = injector.apply(ev) {
                                                debug!(%err, "input event apply error");
                                            }
                                        }
                                        InputCommand::UpdateBounds(w, h) => {
                                            injector.update_screen_size(w, h);
                                        }
                                    }
                                }
                            })
                            .ok();
                    }

                    let settings = Arc::new(Mutex::new(DynamicStreamSettings {
                        bitrate_kbps: init_bitrate,
                        fps,
                        monitor_index: mon_idx,
                        reconfigure_encoder: false,
                        switch_monitor: false,
                    }));
                    abr = Some(AdaptiveController::new(init_bitrate, fps));
                    stream_settings = Some(Arc::clone(&settings));

                    // 有界新鲜度槽位（容量 1）
                    let slot = FreshnessSlot::<OutgoingVideoFrame>::shared();

                    // 1) 采集 + H.264 编码线程（支持运行时 ABR 重配与多屏切换）
                    let cap_stop = Arc::clone(&stop_flag);
                    let cap_idr = Arc::clone(&force_idr);
                    let cap_slot = Arc::clone(&slot);
                    let cap_settings = Arc::clone(&settings);
                    let cap_ctrl_tx = ctrl_tx.clone();
                    let cap_input_tx = input_tx.clone();
                    let cap_max_w = Arc::clone(&active_max_width);

                    std::thread::Builder::new()
                        .name("drift-capture-encode".to_string())
                        .spawn(move || {
                            let mut capturer = match ScreenCapturer::by_index(mon_idx) {
                                Ok(c) => c,
                                Err(err) => {
                                    error!(%err, "failed to initialize screen capturer");
                                    return;
                                }
                            };
                            let mut encoder =
                                match H264Encoder::with_settings(max_width as usize, init_bitrate, fps)
                                {
                                    Ok(e) => e,
                                    Err(err) => {
                                        error!(%err, "failed to create H.264 encoder");
                                        return;
                                    }
                                };

                            let mut cur_fps = fps;
                            let mut frame_id = 1u64;

                            while !cap_stop.load(Ordering::Relaxed) {
                                let tick = Instant::now();

                                // 检查是否有 ABR 码率/帧率调整或多屏切换请求
                                let (do_reconf, do_switch, target_br, target_fps, target_mon) = {
                                    let mut guard =
                                        cap_settings.lock().unwrap_or_else(|e| e.into_inner());
                                    let reconf = guard.reconfigure_encoder;
                                    let sw = guard.switch_monitor;
                                    guard.reconfigure_encoder = false;
                                    guard.switch_monitor = false;
                                    (
                                        reconf,
                                        sw,
                                        guard.bitrate_kbps,
                                        guard.fps,
                                        guard.monitor_index,
                                    )
                                };

                                if do_switch {
                                    match ScreenCapturer::by_index(target_mon) {
                                        Ok(new_cap) => {
                                            let (sw, sh) = new_cap.screen_dimensions();
                                            let mw = cap_max_w.load(Ordering::Relaxed);
                                            let (ew, eh) =
                                                compute_target_dims(sw as usize, sh as usize, mw);
                                            info!(
                                                monitor = new_cap.monitor_index(),
                                                sw, sh, ew, eh, "switched active monitor"
                                            );
                                            if let Some(tx) = &cap_input_tx {
                                                let _ = tx.try_send(InputCommand::UpdateBounds(sw, sh));
                                            }
                                            let _ = cap_ctrl_tx.try_send(ControlMessage::StreamInfo {
                                                width: ew as u16,
                                                height: eh as u16,
                                                fps: cur_fps,
                                                codec: "h264".to_string(),
                                                screen_width: sw,
                                                screen_height: sh,
                                                monitor_index: new_cap.monitor_index(),
                                                monitor_count: new_cap.monitor_count(),
                                            });
                                            capturer = new_cap;
                                            encoder.force_keyframe();
                                        }
                                        Err(err) => warn!(%err, "failed to switch monitor"),
                                    }
                                }

                                if do_reconf {
                                    if let Err(err) = encoder.reconfigure(target_br, target_fps) {
                                        warn!(%err, "failed to reconfigure H.264 encoder");
                                    } else {
                                        cur_fps = target_fps.clamp(5, 60);
                                        info!(
                                            bitrate_kbps = target_br,
                                            fps = cur_fps,
                                            "ABR updated encoder settings"
                                        );
                                    }
                                }

                                let captured = match capturer.capture() {
                                    Ok(f) => f,
                                    Err(err) => {
                                        warn!(%err, "screen capture error");
                                        std::thread::sleep(Duration::from_millis(50));
                                        continue;
                                    }
                                };

                                let need_idr = cap_idr.swap(false, Ordering::Relaxed);
                                match encoder.encode_rgba(
                                    &captured.rgba,
                                    captured.width,
                                    captured.height,
                                    need_idr,
                                ) {
                                    Ok(pkt) if !pkt.data.is_empty() => {
                                        let flags = if pkt.keyframe { FLAG_KEYFRAME } else { 0 };
                                        let header = VideoFrameHeader {
                                            frame_id,
                                            pts_us: now_us(),
                                            width: pkt.width,
                                            height: pkt.height,
                                            codec: CODEC_H264,
                                            flags,
                                            payload_len: pkt.data.len() as u32,
                                        };
                                        cap_slot.push(OutgoingVideoFrame {
                                            header,
                                            payload: pkt.data,
                                        });
                                        frame_id += 1;
                                    }
                                    Ok(_) => {}
                                    Err(err) => {
                                        warn!(%err, "H.264 encode failed");
                                    }
                                }

                                let frame_interval =
                                    Duration::from_secs_f64(1.0 / cur_fps.max(1) as f64);
                                let elapsed = tick.elapsed();
                                if elapsed < frame_interval {
                                    std::thread::sleep(frame_interval - elapsed);
                                }
                            }
                            info!(
                                dropped = cap_slot.dropped_count(),
                                "capture/encode loop stopped"
                            );
                        })
                        .ok();

                    // 2) QUIC 每帧独立单向流发送任务
                    let tx_conn = connection.clone();
                    let tx_stop = Arc::clone(&stop_flag);
                    let tx_slot = Arc::clone(&slot);
                    tokio::spawn(async move {
                        while !tx_stop.load(Ordering::Relaxed) {
                            let slot_ref = Arc::clone(&tx_slot);
                            let next = tokio::task::spawn_blocking(move || {
                                slot_ref.wait_take_timeout(Duration::from_millis(100))
                            })
                            .await
                            .ok()
                            .flatten();

                            let Some(frame) = next else {
                                continue;
                            };

                            match tx_conn.open_uni().await {
                                Ok(mut uni) => {
                                    if let Err(err) =
                                        write_video_frame(&mut uni, &frame.header, &frame.payload)
                                            .await
                                    {
                                        debug!(%err, "failed to write video uni-stream");
                                        break;
                                    }
                                    let _ = uni.finish();
                                }
                                Err(err) => {
                                    debug!(%err, "connection closed while opening video stream");
                                    break;
                                }
                            }
                        }
                    });

                    stream_started = true;
                }
                ControlMessage::StreamFeedback {
                    rtt_ms,
                    decoded_fps,
                    dropped_frames,
                    direct,
                } => {
                    if let (Some(ctrl), Some(settings)) = (abr.as_mut(), stream_settings.as_ref()) {
                        let decision = ctrl.on_feedback(rtt_ms, decoded_fps, dropped_frames, direct);
                        if decision.should_reconfigure {
                            let mut guard = settings.lock().unwrap_or_else(|e| e.into_inner());
                            guard.bitrate_kbps = decision.bitrate_kbps;
                            guard.fps = decision.fps;
                            guard.reconfigure_encoder = true;
                        }
                    }
                }
                ControlMessage::SwitchMonitor { monitor_index } => {
                    if let Some(settings) = &stream_settings {
                        let mut guard = settings.lock().unwrap_or_else(|e| e.into_inner());
                        guard.monitor_index = monitor_index;
                        guard.switch_monitor = true;
                    }
                }
                ControlMessage::RequestKeyframe => {
                    debug!(%peer_id, "keyframe requested by client");
                    force_idr.store(true, Ordering::Relaxed);
                }
                ControlMessage::ClipboardText { text } => {
                    if stream_started && self.enable_clipboard {
                        if let Err(err) = clipboard_state.apply_remote_text(text) {
                            debug!(%err, "failed to apply remote clipboard text");
                        }
                    }
                }
                ControlMessage::Input(ev) => {
                    if stream_started {
                        if let Some(tx) = &input_tx {
                            let _ = tx.try_send(InputCommand::Event(ev));
                        }
                    }
                }
                ControlMessage::Pong { .. }
                | ControlMessage::StreamInfo { .. }
                | ControlMessage::AuthFailed { .. } => {
                    debug!(%peer_id, "ignoring client-bound message on host");
                }
            }
        }

        stop_flag.store(true, Ordering::Relaxed);
        drop(input_tx);
        drop(ctrl_tx);
        let _ = send_task.await;
        info!(%peer_id, "client session ended");
        Ok(())
    }
}

/// 独立 QUIC 文件传输协议处理器（ALPN = `/drift/file/v1`）。
#[derive(Debug, Clone)]
struct FileTransferHandler {
    allow_peers: Arc<HashSet<EndpointId>>,
    access_token: Option<Arc<String>>,
    transfer_dir: Arc<PathBuf>,
    enabled: bool,
}

impl ProtocolHandler for FileTransferHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer_id = connection.remote_id();
        if !self.allow_peers.is_empty() && !self.allow_peers.contains(&peer_id) {
            warn!(%peer_id, "rejected unauthorized file transfer peer");
            return Err(AcceptError::from_err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "peer not in allowlist",
            )));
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

        if !self.enabled {
            let _ = write_frame(
                &mut send,
                &FileResponse::Error {
                    message: "file transfer is disabled on host (--no-file-transfer)".to_string(),
                },
            )
            .await;
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
            return Ok(());
        }

        let provided_token = match &req {
            FileRequest::Push { access_token, .. }
            | FileRequest::Pull { access_token, .. }
            | FileRequest::List { access_token } => access_token.as_deref(),
        };
        if !verify_access_token(
            self.access_token.as_deref().map(String::as_str),
            provided_token,
        ) {
            warn!(%peer_id, "rejected file transfer: invalid access token");
            let _ = write_frame(
                &mut send,
                &FileResponse::Error {
                    message: "invalid or missing access token".to_string(),
                },
            )
            .await;
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
            return Ok(());
        }

        match req {
            FileRequest::List { .. } => {
                if let Err(err) = tokio::fs::create_dir_all(self.transfer_dir.as_ref()).await {
                    let _ = write_frame(
                        &mut send,
                        &FileResponse::Error {
                            message: format!("failed to prepare transfer dir: {err}"),
                        },
                    )
                    .await;
                } else {
                    let mut files = Vec::new();
                    match tokio::fs::read_dir(self.transfer_dir.as_ref()).await {
                        Ok(mut rd) => {
                            while let Ok(Some(entry)) = rd.next_entry().await {
                                if let Ok(meta) = entry.metadata().await {
                                    if meta.is_file() {
                                        let name = entry.file_name().to_string_lossy().to_string();
                                        if !name.ends_with(".drift.part") {
                                            files.push(RemoteFileEntry {
                                                name,
                                                size: meta.len(),
                                            });
                                        }
                                    }
                                }
                            }
                            files.sort_by(|a, b| a.name.cmp(&b.name));
                            let _ = write_frame(
                                &mut send,
                                &FileResponse::ListResult {
                                    dir: self.transfer_dir.display().to_string(),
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
            FileRequest::Push { filename, size, .. } => {
                let safe_name = match sanitize_filename(&filename) {
                    Ok(n) => n,
                    Err(msg) => {
                        let _ = write_frame(&mut send, &FileResponse::Error { message: msg }).await;
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed())
                            .await;
                        return Ok(());
                    }
                };
                if let Err(err) = tokio::fs::create_dir_all(self.transfer_dir.as_ref()).await {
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

                let final_path = self.transfer_dir.join(&safe_name);
                let part_path = self.transfer_dir.join(format!("{safe_name}.drift.part"));

                let mut file = match tokio::fs::File::create(&part_path).await {
                    Ok(f) => f,
                    Err(err) => {
                        let _ = write_frame(
                            &mut send,
                            &FileResponse::Error {
                                message: format!("failed to create file: {err}"),
                            },
                        )
                        .await;
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed())
                            .await;
                        return Ok(());
                    }
                };

                if write_frame(&mut send, &FileResponse::Ready).await.is_err() {
                    let _ = tokio::fs::remove_file(&part_path).await;
                    return Ok(());
                }

                info!(%peer_id, file = %safe_name, size, "receiving file from client");
                let mut buf = vec![0u8; FILE_CHUNK_SIZE];
                let mut remaining = size;
                let mut received = 0u64;
                let mut hasher = Crc32::new();
                let mut transfer_err: Option<String> = None;

                while remaining > 0 {
                    let to_read = (remaining as usize).min(buf.len());
                    match recv.read(&mut buf[..to_read]).await {
                        Ok(Some(n)) if n > 0 => {
                            if let Err(err) = file.write_all(&buf[..n]).await {
                                transfer_err = Some(format!("disk write error: {err}"));
                                break;
                            }
                            hasher.update(&buf[..n]);
                            received += n as u64;
                            remaining -= n as u64;
                        }
                        Ok(_) => {
                            transfer_err = Some(format!(
                                "unexpected EOF after {received}/{size} bytes"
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
                    drop(file);
                    let _ = tokio::fs::remove_file(&part_path).await;
                    warn!(%peer_id, file = %safe_name, %msg, "file upload failed");
                    let _ = write_frame(&mut send, &FileResponse::Error { message: msg }).await;
                } else {
                    let _ = file.flush().await;
                    drop(file);
                    if let Err(err) = tokio::fs::rename(&part_path, &final_path).await {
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
            FileRequest::Pull { filename, .. } => {
                let safe_name = match sanitize_filename(&filename) {
                    Ok(n) => n,
                    Err(msg) => {
                        let _ = write_frame(&mut send, &FileResponse::Error { message: msg }).await;
                        let _ = send.finish();
                        let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed())
                            .await;
                        return Ok(());
                    }
                };
                let target_path = self.transfer_dir.join(&safe_name);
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

                info!(%peer_id, file = %safe_name, size, "sending file to client");
                if write_frame(
                    &mut send,
                    &FileResponse::FileMeta {
                        filename: safe_name.clone(),
                        size,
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

/// 独立 QUIC 实时音频流协议处理器（ALPN = `/drift/audio/v1`）。
#[derive(Debug, Clone)]
struct AudioHandler {
    allow_peers: Arc<HashSet<EndpointId>>,
    access_token: Option<Arc<String>>,
    enabled: bool,
}

impl ProtocolHandler for AudioHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer_id = connection.remote_id();
        if !self.allow_peers.is_empty() && !self.allow_peers.contains(&peer_id) {
            warn!(%peer_id, "rejected unauthorized audio peer");
            return Err(AcceptError::from_err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "peer not in allowlist",
            )));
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

        if !self.enabled {
            let _ = write_frame(
                &mut send,
                &AudioStartResponse::Error {
                    message: "audio streaming is disabled on host (--no-audio)".to_string(),
                },
            )
            .await;
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_secs(3), connection.closed()).await;
            return Ok(());
        }

        if !verify_access_token(
            self.access_token.as_deref().map(String::as_str),
            req.access_token.as_deref(),
        ) {
            warn!(%peer_id, "rejected audio stream: invalid access token");
            let _ = write_frame(
                &mut send,
                &AudioStartResponse::Error {
                    message: "invalid or missing access token".to_string(),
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

        info!(%peer_id, sample_rate, "streaming live audio to client");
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

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "drift_host=info,drift_transport=info,drift_media=info".into()),
        )
        .init();

    let args = Args::parse();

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

    let file_cfg = load_app_config(args.config.as_deref())?;
    let hp = file_cfg.host;

    let relay_url = match args.relay_url {
        Some(url) => Some(url),
        None => match hp.relay_url {
            Some(raw) => Some(raw.parse()?),
            None => None,
        },
    };
    let key_path = args
        .key_path
        .or(hp.key_path)
        .unwrap_or_else(|| PathBuf::from("host.key"));

    let mut allow_peers = HashSet::new();
    for raw in hp.allow_peers.iter().chain(args.allow_peers.iter()) {
        allow_peers.insert(parse_endpoint_id(raw)?);
    }

    let access_token = args
        .access_token
        .or(hp.access_token)
        .filter(|s| !s.is_empty())
        .map(Arc::new);
    let transfer_dir = Arc::new(
        args.transfer_dir
            .or(hp.transfer_dir)
            .unwrap_or_else(|| PathBuf::from("drift-shared")),
    );
    let enable_file_transfer = !args.no_file_transfer && hp.file_transfer.unwrap_or(true);

    let allow_input = !args.no_input && hp.allow_input.unwrap_or(true);
    let enable_clipboard = !args.no_clipboard && hp.clipboard.unwrap_or(true);
    let enable_audio = !args.no_audio && hp.audio.unwrap_or(true);
    let default_monitor = args.monitor.or(hp.monitor).unwrap_or(0);
    let default_bitrate_kbps = args.bitrate_kbps.or(hp.bitrate_kbps).unwrap_or(4000);

    let cfg = TransportConfig {
        key_path: Some(key_path),
        relay_url: relay_url.clone(),
        enable_n0_discovery: args.enable_n0_discovery,
        alpns: vec![ALPN.to_vec(), ALPN_FILE.to_vec(), ALPN_AUDIO.to_vec()],
    };

    let endpoint = bind_endpoint(&cfg).await?;
    endpoint.online().await;

    let endpoint_id = endpoint.id();
    let ticket = format_ticket(&endpoint);

    println!("============================================================");
    println!(
        "drift-host ready ({}/{})",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("Endpoint ID : {endpoint_id}");
    if let Some(relay) = &relay_url {
        println!("Custom Relay: {relay}");
    } else {
        println!("Relay Mode  : default (n0 public)");
    }
    if allow_peers.is_empty() {
        println!("Allowlist   : open (use --allow-peer <ID> to restrict)");
    } else {
        println!("Allowlist   : {} peer(s)", allow_peers.len());
    }
    println!(
        "Access Token: {}",
        if access_token.is_some() {
            "enabled"
        } else {
            "disabled (use --access-token to require passphrase)"
        }
    );
    println!(
        "File Share  : {} (dir: {})",
        if enable_file_transfer {
            "enabled"
        } else {
            "disabled"
        },
        transfer_dir.display()
    );
    println!(
        "Features    : input={} | clipboard={} | audio={} | monitor={} | max_bitrate={}kbps",
        allow_input, enable_clipboard, enable_audio, default_monitor, default_bitrate_kbps
    );
    println!("Ticket      : {ticket}");
    println!("============================================================");

    let allow_peers = Arc::new(allow_peers);
    let handler = SessionHandler {
        allow_peers: Arc::clone(&allow_peers),
        access_token: access_token.clone(),
        allow_input,
        enable_clipboard,
        default_monitor,
        default_bitrate_kbps,
    };
    let file_handler = FileTransferHandler {
        allow_peers: Arc::clone(&allow_peers),
        access_token: access_token.clone(),
        transfer_dir,
        enabled: enable_file_transfer,
    };
    let audio_handler = AudioHandler {
        allow_peers,
        access_token,
        enabled: enable_audio,
    };
    let router = Router::builder(endpoint)
        .accept(ALPN, handler)
        .accept(ALPN_FILE, file_handler)
        .accept(ALPN_AUDIO, audio_handler)
        .spawn();

    tokio::signal::ctrl_c().await?;
    info!("shutting down drift-host...");
    router.shutdown().await?;
    Ok(())
}
