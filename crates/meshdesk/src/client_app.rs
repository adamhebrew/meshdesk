use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use arboard::Clipboard;
use bytes::Bytes;
use meshdesk_media::{
    audio::{decode_ima_adpcm_mono, spawn_audio_playback_thread},
    clipboard::ClipboardState,
    codec::{DecodedDisplayFrame, H264Decoder},
    freshness::FreshnessSlot,
};
use meshdesk_proto::{
    ALPN, ALPN_AUDIO, ALPN_FILE, AUDIO_CODEC_ADPCM_IMA, AudioStartRequest, AudioStartResponse,
    ControlMessage, Crc32, FILE_CHUNK_SIZE, FileRequest, FileResponse, InputEvent, KeyCode,
    MouseButtonKind, VideoFrameHeader, read_audio_frame, read_frame, read_video_frame, write_frame,
};
use meshdesk_transport::{
    TransportConfig, bind_endpoint,
    config::{default_data_dir, prune_dir_to_budget},
    path::{ActivePathKind, inspect_active_path},
    resolve_target_addr,
};
use iroh::RelayUrl;
use minifb::{Key, MouseButton, MouseMode, ScaleMode, Window, WindowOptions};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc};
use tracing::{debug, info, warn};

use crate::host_service::{HostRuntimeConfig, print_host_banner, spawn_host_router};

/// 主控端运行参数（当 `host_service` 为 `Some` 时，与本机被控服务共享同一个 Endpoint 同时运行）。
#[derive(Debug, Clone)]
pub struct ClientRuntimeConfig {
    pub ticket: Option<String>,
    pub peer_id: Option<String>,
    pub relay_url: Option<RelayUrl>,
    pub key_path: PathBuf,
    pub access_token: Option<String>,
    pub enable_n0_discovery: bool,
    pub send_file: Option<PathBuf>,
    pub remote_name: Option<String>,
    pub pull_file: Option<String>,
    pub out: Option<PathBuf>,
    pub list_remote_files: bool,
    pub max_width: u16,
    pub fps: u8,
    pub bitrate_kbps: u32,
    pub monitor: usize,
    pub view_only: bool,
    pub enable_clipboard: bool,
    pub enable_audio: bool,
    pub auto_reconnect: bool,
    pub max_screenshots_mb: u64,
    pub count: u64,
    pub interval_ms: u64,
    pub interactive: bool,
}

struct RawEncodedVideo {
    header: VideoFrameHeader,
    payload: Bytes,
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 纯 Rust 无损保存 24-bit BMP 截图（零外部依赖，Windows/macOS 均可直接双击打开）。
fn save_screenshot_bmp(
    framebuffer: &[u32],
    width: usize,
    height: usize,
    max_screenshots_mb: u64,
) -> Result<PathBuf> {
    if width == 0 || height == 0 || framebuffer.len() < width * height {
        bail!("framebuffer is empty");
    }
    let shots_dir = default_data_dir().join("screenshots");
    let _ = std::fs::create_dir_all(&shots_dir);
    let filename = shots_dir.join(format!("meshdesk-shot-{}.bmp", now_secs()));
    let row_raw = width * 3;
    let row_stride = (row_raw + 3) & !3;
    let pixel_bytes = row_stride * height;
    let file_size = (54 + pixel_bytes) as u32;

    let mut out = Vec::with_capacity(54 + pixel_bytes);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    let pad = row_stride - row_raw;
    for y in (0..height).rev() {
        let row = &framebuffer[y * width..(y + 1) * width];
        for &px in row {
            let r = ((px >> 16) & 0xFF) as u8;
            let g = ((px >> 8) & 0xFF) as u8;
            let b = (px & 0xFF) as u8;
            out.push(b);
            out.push(g);
            out.push(r);
        }
        for _ in 0..pad {
            out.push(0);
        }
    }

    let mut f = std::fs::File::create(&filename)
        .with_context(|| format!("failed to create screenshot {}", filename.display()))?;
    f.write_all(&out)?;
    drop(f);
    prune_dir_to_budget(
        &shots_dir,
        ".bmp",
        max_screenshots_mb.max(10) * 1024 * 1024,
        30,
    );
    Ok(filename)
}

/// 切入仅观看模式时自动释放所有已按下的鼠标与键盘键，避免被控端卡键。
fn release_all_inputs(
    last_buttons: &mut [bool; 3],
    last_keys: &mut HashSet<Key>,
    ctrl_tx: &mpsc::Sender<ControlMessage>,
) {
    let kinds = [
        MouseButtonKind::Left,
        MouseButtonKind::Right,
        MouseButtonKind::Middle,
    ];
    for (idx, kind) in kinds.iter().enumerate() {
        if last_buttons[idx] {
            last_buttons[idx] = false;
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::MouseButton {
                button: *kind,
                pressed: false,
            }));
        }
    }
    for key in last_keys.drain() {
        if let Some(code) = map_minifb_key(key) {
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::Key {
                key: code,
                pressed: false,
            }));
        }
    }
}

/// 启动实时远控桌面窗口；当 `host_service` 为 `Some` 时，同时在同一节点上提供本机被控服务（双向互控）。
pub fn run_remote_desktop_gui(
    cfg: ClientRuntimeConfig,
    host_service: Option<HostRuntimeConfig>,
) -> Result<()> {
    let display_slot = FreshnessSlot::<DecodedDisplayFrame>::shared();
    let encoded_slot = FreshnessSlot::<RawEncodedVideo>::shared();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let muted_flag = Arc::new(AtomicBool::new(false));
    let status_text = Arc::new(Mutex::new("正在连接...".to_string()));
    let live_fps = Arc::new(AtomicU32::new(0));
    let clipboard_state = ClipboardState::shared();
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlMessage>(256);
    let dual_mode = host_service.is_some();

    let audio_ring = if cfg.enable_audio {
        match spawn_audio_playback_thread(Arc::clone(&stop_flag), Arc::clone(&muted_flag)) {
            Ok(ring) => Some(ring),
            Err(err) => {
                warn!(%err, "client audio playback unavailable; continuing without audio");
                None
            }
        }
    } else {
        None
    };

    // 1) 独立解码线程
    let dec_stop = Arc::clone(&stop_flag);
    let dec_in = Arc::clone(&encoded_slot);
    let dec_out = Arc::clone(&display_slot);
    let dec_ctrl = ctrl_tx.clone();
    std::thread::Builder::new()
        .name("meshdesk-h264-decoder".to_string())
        .spawn(move || {
            let mut decoder = match H264Decoder::new() {
                Ok(d) => d,
                Err(err) => {
                    warn!(%err, "failed to initialize H.264 decoder");
                    return;
                }
            };
            while !dec_stop.load(Ordering::Relaxed) {
                let Some(pkt) = dec_in.wait_take_timeout(Duration::from_millis(50)) else {
                    continue;
                };
                match decoder.decode_to_display(pkt.header.frame_id, pkt.header.pts_us, &pkt.payload)
                {
                    Ok(Some(frame)) => {
                        dec_out.push(frame);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        debug!(%err, "H.264 decode error; requesting keyframe");
                        let _ = dec_ctrl.try_send(ControlMessage::RequestKeyframe);
                    }
                }
            }
        })
        .context("failed to spawn decoder thread")?;

    // 2) 本地剪贴板轮询线程
    if cfg.enable_clipboard {
        let clip_stop = Arc::clone(&stop_flag);
        let clip_state = Arc::clone(&clipboard_state);
        let clip_tx = ctrl_tx.clone();
        std::thread::Builder::new()
            .name("meshdesk-client-clipboard".to_string())
            .spawn(move || {
                let mut clipboard = match Clipboard::new() {
                    Ok(c) => c,
                    Err(err) => {
                        warn!(%err, "client clipboard unavailable");
                        return;
                    }
                };
                while !clip_stop.load(Ordering::Relaxed) {
                    if let Some(text) = clip_state.poll_local_change(&mut clipboard) {
                        let _ = clip_tx.try_send(ControlMessage::ClipboardText { text });
                    }
                    std::thread::sleep(Duration::from_millis(400));
                }
            })
            .ok();
    }

    // 3) 后台 Tokio 网络线程（可选同时承载本机被控 Router + 主控自动重连会话）
    let net_stop = Arc::clone(&stop_flag);
    let net_encoded = Arc::clone(&encoded_slot);
    let net_display = Arc::clone(&display_slot);
    let net_status = Arc::clone(&status_text);
    let net_fps = Arc::clone(&live_fps);
    let net_clip = Arc::clone(&clipboard_state);
    let net_audio_ring = audio_ring.clone();
    let net_cfg = cfg.clone();

    std::thread::Builder::new()
        .name("meshdesk-net-runtime".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .max_blocking_threads(4)
                .thread_stack_size(1024 * 1024)
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(err) => {
                    warn!(%err, "failed to create tokio runtime");
                    net_stop.store(true, Ordering::Relaxed);
                    return;
                }
            };

            rt.block_on(async move {
                let alpns = if host_service.is_some() {
                    vec![ALPN.to_vec(), ALPN_FILE.to_vec(), ALPN_AUDIO.to_vec()]
                } else {
                    vec![]
                };
                let transport_cfg = TransportConfig {
                    key_path: Some(net_cfg.key_path.clone()),
                    relay_url: net_cfg.relay_url.clone(),
                    enable_n0_discovery: net_cfg.enable_n0_discovery,
                    alpns,
                };

                let endpoint = match bind_endpoint(&transport_cfg).await {
                    Ok(ep) => ep,
                    Err(err) => {
                        warn!(%err, "failed to bind iroh endpoint");
                        net_stop.store(true, Ordering::Relaxed);
                        return;
                    }
                };
                endpoint.online().await;
                let my_id = endpoint.id();
                info!(%my_id, dual_mode = host_service.is_some(), "meshdesk endpoint online");

                // 若启用双端模式，在同一 Endpoint 上同步启动本机被控服务
                let host_router = if let Some(hcfg) = host_service {
                    print_host_banner(
                        &endpoint,
                        net_cfg.relay_url.as_ref(),
                        &hcfg,
                        "HOST+CLIENT",
                    );
                    Some(spawn_host_router(
                        endpoint.clone(),
                        Arc::new(RwLock::new(hcfg)),
                    ))
                } else {
                    None
                };

                let target = match resolve_target_addr(
                    net_cfg.ticket.as_deref(),
                    net_cfg.peer_id.as_deref(),
                    net_cfg.relay_url.as_ref(),
                ) {
                    Ok(t) => t,
                    Err(err) => {
                        warn!(%err, "invalid target peer/ticket");
                        net_stop.store(true, Ordering::Relaxed);
                        if let Some(router) = host_router {
                            let _ = router.shutdown().await;
                        }
                        endpoint.close().await;
                        return;
                    }
                };

                let mut backoff_secs = 1u64;

                while !net_stop.load(Ordering::Relaxed) {
                    if let Ok(mut s) = net_status.lock() {
                        *s = "正在连接...".to_string();
                    }

                    let conn = match endpoint.connect(target.clone(), ALPN).await {
                        Ok(c) => {
                            backoff_secs = 1;
                            c
                        }
                        Err(err) => {
                            warn!(%err, "connect failed");
                            if !net_cfg.auto_reconnect {
                                net_stop.store(true, Ordering::Relaxed);
                                break;
                            }
                            if let Ok(mut s) = net_status.lock() {
                                *s = format!("重连倒计时 {backoff_secs}秒...");
                            }
                            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                            backoff_secs = (backoff_secs * 2).min(10);
                            continue;
                        }
                    };

                    let initial_path = inspect_active_path(&conn);
                    info!(path = %initial_path, "connected to remote meshdesk peer");

                    let Ok((mut ctrl_send, mut ctrl_recv)) = conn.open_bi().await else {
                        continue;
                    };

                    if write_frame(
                        &mut ctrl_send,
                        &ControlMessage::StartStream {
                            max_width: net_cfg.max_width,
                            fps: net_cfg.fps,
                            bitrate_kbps: net_cfg.bitrate_kbps,
                            monitor_index: net_cfg.monitor,
                            access_token: net_cfg.access_token.clone(),
                        },
                    )
                    .await
                    .is_err()
                    {
                        continue;
                    }

                    let session_ended = Arc::new(AtomicBool::new(false));
                    let auth_failed = Arc::new(AtomicBool::new(false));
                    let monitor_label = Arc::new(Mutex::new(format!("屏#{}", net_cfg.monitor)));

                    let recv_ended = Arc::clone(&session_ended);
                    let recv_auth_failed = Arc::clone(&auth_failed);
                    let recv_status = Arc::clone(&net_status);
                    let recv_clip = Arc::clone(&net_clip);
                    let recv_mon = Arc::clone(&monitor_label);
                    let clip_enabled = net_cfg.enable_clipboard;
                    let ctrl_recv_task = tokio::spawn(async move {
                        while let Ok(Some(msg)) =
                            read_frame::<_, ControlMessage>(&mut ctrl_recv).await
                        {
                            match msg {
                                ControlMessage::AuthFailed { reason } => {
                                    warn!(%reason, "remote host rejected session authentication");
                                    if let Ok(mut s) = recv_status.lock() {
                                        *s = format!("认证失败：{reason}");
                                    }
                                    recv_auth_failed.store(true, Ordering::Relaxed);
                                    break;
                                }
                                ControlMessage::StreamInfo {
                                    width,
                                    height,
                                    fps,
                                    codec,
                                    monitor_index,
                                    monitor_count,
                                    ..
                                } => {
                                    info!(
                                        width,
                                        height,
                                        fps,
                                        %codec,
                                        monitor_index,
                                        monitor_count,
                                        "stream info updated"
                                    );
                                    if let Ok(mut m) = recv_mon.lock() {
                                        *m = format!("屏#{}/{}", monitor_index, monitor_count.max(1));
                                    }
                                }
                                ControlMessage::ClipboardText { text } => {
                                    if clip_enabled {
                                        if let Err(err) = recv_clip.apply_remote_text(text) {
                                            debug!(%err, "failed to apply host clipboard");
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        recv_ended.store(true, Ordering::Relaxed);
                    });

                    let rx_conn = conn.clone();
                    let rx_ended = Arc::clone(&session_ended);
                    let rx_stop = Arc::clone(&net_stop);
                    let rx_encoded = Arc::clone(&net_encoded);
                    let latest_frame_id = Arc::new(AtomicU64::new(0));
                    let video_rx_sem = Arc::new(Semaphore::new(4));
                    let video_rx_task = tokio::spawn(async move {
                        while !rx_stop.load(Ordering::Relaxed) && !rx_ended.load(Ordering::Relaxed)
                        {
                            let Ok(mut uni) = rx_conn.accept_uni().await else {
                                break;
                            };
                            let Ok(permit) = Arc::clone(&video_rx_sem).acquire_owned().await else {
                                break;
                            };
                            let slot_ref = Arc::clone(&rx_encoded);
                            let latest_ref = Arc::clone(&latest_frame_id);
                            tokio::spawn(async move {
                                let _permit = permit;
                                match read_video_frame(&mut uni).await {
                                    Ok((header, payload)) => {
                                        let prev =
                                            latest_ref.fetch_max(header.frame_id, Ordering::Relaxed);
                                        if header.frame_id > prev {
                                            slot_ref.push(RawEncodedVideo { header, payload });
                                        }
                                    }
                                    Err(err) => {
                                        debug!(%err, "failed to read incoming video frame");
                                    }
                                }
                            });
                        }
                        rx_ended.store(true, Ordering::Relaxed);
                    });

                    let audio_rx_task = net_audio_ring.as_ref().map(|ring| {
                        let a_ep = endpoint.clone();
                        let a_target = target.clone();
                        let a_token = net_cfg.access_token.clone();
                        let a_ring = Arc::clone(ring);
                        let a_stop = Arc::clone(&net_stop);
                        let a_ended = Arc::clone(&session_ended);
                        tokio::spawn(async move {
                            let Ok(audio_conn) = a_ep.connect(a_target, ALPN_AUDIO).await else {
                                debug!("failed to open audio connection");
                                return;
                            };
                            let Ok((mut a_send, mut a_recv)) = audio_conn.open_bi().await else {
                                return;
                            };
                            if write_frame(
                                &mut a_send,
                                &AudioStartRequest {
                                    access_token: a_token,
                                },
                            )
                            .await
                            .is_err()
                            {
                                return;
                            }
                            let _ = a_send.finish();

                            match read_frame::<_, AudioStartResponse>(&mut a_recv).await {
                                Ok(Some(AudioStartResponse::Ready {
                                    sample_rate,
                                    channels,
                                    codec,
                                })) => {
                                    info!(sample_rate, channels, codec, "remote audio channel active");
                                }
                                Ok(Some(AudioStartResponse::Error { message })) => {
                                    warn!(%message, "remote audio disabled or unavailable");
                                    return;
                                }
                                _ => return,
                            }

                            let latest_seq = Arc::new(AtomicU64::new(0));
                            while !a_stop.load(Ordering::Relaxed) && !a_ended.load(Ordering::Relaxed) {
                                let Ok(mut uni) = audio_conn.accept_uni().await else {
                                    break;
                                };
                                let ring_ref = Arc::clone(&a_ring);
                                let seq_ref = Arc::clone(&latest_seq);
                                tokio::spawn(async move {
                                    if let Ok((hdr, payload)) = read_audio_frame(&mut uni).await {
                                        let prev = seq_ref.fetch_max(hdr.seq, Ordering::Relaxed);
                                        if hdr.seq > prev && hdr.codec == AUDIO_CODEC_ADPCM_IMA {
                                            let pcm = decode_ima_adpcm_mono(&payload);
                                            ring_ref.push_mono(&pcm, hdr.sample_rate);
                                        }
                                    }
                                });
                            }
                            audio_conn.close(0u32.into(), b"audio ended");
                        })
                    });

                    let mut last_kind = initial_path.kind;
                    let mut feedback_tick = tokio::time::interval(Duration::from_secs(1));

                    while !net_stop.load(Ordering::Relaxed)
                        && !session_ended.load(Ordering::Relaxed)
                    {
                        tokio::select! {
                            maybe_msg = ctrl_rx.recv() => {
                                let Some(msg) = maybe_msg else {
                                    net_stop.store(true, Ordering::Relaxed);
                                    break;
                                };
                                if let Err(err) = write_frame(&mut ctrl_send, &msg).await {
                                    warn!(%err, "control stream write failed");
                                    break;
                                }
                            }
                            _ = feedback_tick.tick() => {
                                let snap = inspect_active_path(&conn);
                                if snap.kind != last_kind {
                                    if snap.kind == ActivePathKind::Direct {
                                        info!(path = %snap, ">>> HOLE PUNCH UPGRADE: DIRECT P2P active");
                                    } else {
                                        info!(from = %last_kind, to = %snap.kind, "transport path changed");
                                    }
                                    last_kind = snap.kind;
                                }
                                let rtt_ms = snap
                                    .rtt
                                    .map(|d| (d.as_secs_f64() * 1000.0) as f32)
                                    .unwrap_or(50.0);
                                let mon = monitor_label
                                    .lock()
                                    .map(|m| m.clone())
                                    .unwrap_or_default();
                                let kind_zh = match snap.kind {
                                    ActivePathKind::Direct => "直连",
                                    ActivePathKind::Relay => "中继",
                                    ActivePathKind::Unknown => "探测中",
                                };
                                if let Ok(mut s) = net_status.lock() {
                                    *s = format!("{kind_zh} | {mon} | 延迟 {rtt_ms:.1}ms");
                                }
                                let fb = ControlMessage::StreamFeedback {
                                    rtt_ms,
                                    decoded_fps: net_fps.load(Ordering::Relaxed).min(255) as u8,
                                    dropped_frames: net_encoded.dropped_count() + net_display.dropped_count(),
                                    direct: snap.kind == ActivePathKind::Direct,
                                };
                                if write_frame(&mut ctrl_send, &fb).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }

                    session_ended.store(true, Ordering::Relaxed);
                    let _ = ctrl_send.finish();
                    conn.close(0u32.into(), b"session ended");
                    ctrl_recv_task.abort();
                    video_rx_task.abort();
                    if let Some(task) = audio_rx_task {
                        task.abort();
                    }
                    if let Some(ring) = &net_audio_ring {
                        ring.clear();
                    }

                    if auth_failed.load(Ordering::Relaxed) {
                        eprintln!("Authentication failed: check --access-token / meshdesk.toml");
                        net_stop.store(true, Ordering::Relaxed);
                        break;
                    }
                    if !net_cfg.auto_reconnect {
                        net_stop.store(true, Ordering::Relaxed);
                        break;
                    }
                    if !net_stop.load(Ordering::Relaxed) {
                        warn!("session disconnected, reconnecting...");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }

                if let Some(router) = host_router {
                    let _ = router.shutdown().await;
                }
                endpoint.close().await;
            });
        })
        .context("failed to spawn network runtime thread")?;

    let mut width = (cfg.max_width as usize).clamp(640, 1920);
    let mut height = (width * 9 / 16).max(360);
    let mut framebuffer = vec![0x0018_1A1Fu32; width * height];

    let mut window = Window::new(
        "MeshDesk 远控 - 正在连接...",
        width,
        height,
        WindowOptions {
            resize: true,
            scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        },
    )
    .context("failed to create native client window")?;
    // 按远控目标帧率限制本地窗口刷新率，避免无意义 60Hz 空转消耗 CPU
    window.set_target_fps((cfg.fps as usize).clamp(15, 60));

    let mut view_only = cfg.view_only;
    let mut last_mouse: Option<(f32, f32)> = None;
    let mut last_buttons = [false; 3];
    let mut last_keys: HashSet<Key> = HashSet::new();
    let mut last_hotkey_time = Instant::now() - Duration::from_secs(1);
    let mut flash_notice: Option<(String, Instant)> = None;

    let mut fps_frames = 0u32;
    let mut fps_timer = Instant::now();

    while window.is_open() && !stop_flag.load(Ordering::Relaxed) {
        if window.is_key_down(Key::RightCtrl) {
            if window.is_key_down(Key::Escape) {
                break;
            }
            if last_hotkey_time.elapsed() >= Duration::from_millis(350) {
                let switch_mon = if window.is_key_down(Key::Key1) {
                    Some(0)
                } else if window.is_key_down(Key::Key2) {
                    Some(1)
                } else if window.is_key_down(Key::Key3) {
                    Some(2)
                } else if window.is_key_down(Key::Key4) {
                    Some(3)
                } else {
                    None
                };

                if let Some(idx) = switch_mon {
                    let _ = ctrl_tx.try_send(ControlMessage::SwitchMonitor { monitor_index: idx });
                    last_hotkey_time = Instant::now();
                } else if window.is_key_down(Key::R) {
                    let _ = ctrl_tx.try_send(ControlMessage::RequestKeyframe);
                    flash_notice = Some(("已刷新关键帧".to_string(), Instant::now()));
                    last_hotkey_time = Instant::now();
                } else if window.is_key_down(Key::V) {
                    view_only = !view_only;
                    if view_only {
                        release_all_inputs(&mut last_buttons, &mut last_keys, &ctrl_tx);
                    }
                    info!(view_only, "toggled view-only mode");
                    flash_notice = Some((
                        if view_only { "仅观看" } else { "键鼠控制" }.to_string(),
                        Instant::now(),
                    ));
                    last_hotkey_time = Instant::now();
                } else if window.is_key_down(Key::S) {
                    match save_screenshot_bmp(&framebuffer, width, height, cfg.max_screenshots_mb) {
                        Ok(path) => {
                            info!(path = %path.display(), "saved remote screenshot");
                            println!("截图已保存：{}", path.display());
                            flash_notice = Some(("截图已保存".to_string(), Instant::now()));
                        }
                        Err(err) => {
                            warn!(%err, "failed to save screenshot");
                        }
                    }
                    last_hotkey_time = Instant::now();
                } else if window.is_key_down(Key::M) {
                    let now_muted = !muted_flag.load(Ordering::Relaxed);
                    muted_flag.store(now_muted, Ordering::Relaxed);
                    if now_muted {
                        if let Some(ring) = &audio_ring {
                            ring.clear();
                        }
                    }
                    info!(muted = now_muted, "toggled remote audio mute");
                    flash_notice = Some((
                        if now_muted { "已静音" } else { "音频开启" }.to_string(),
                        Instant::now(),
                    ));
                    last_hotkey_time = Instant::now();
                }
            }
        }

        if let Some(frame) = display_slot.try_take() {
            width = frame.width;
            height = frame.height;
            framebuffer = frame.xrgb;
            fps_frames += 1;
        }

        if fps_timer.elapsed() >= Duration::from_secs(1) {
            live_fps.store(fps_frames, Ordering::Relaxed);
            let current_fps = fps_frames;
            fps_frames = 0;
            fps_timer = Instant::now();

            let net_info = status_text
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default();
            let dropped = encoded_slot.dropped_count() + display_slot.dropped_count();
            let mut badges = String::new();
            if dual_mode {
                badges.push_str(" [双端互控]");
            }
            if view_only {
                badges.push_str(" [仅观看]");
            }
            if muted_flag.load(Ordering::Relaxed) || !cfg.enable_audio {
                badges.push_str(" [静音]");
            }
            let notice = match &flash_notice {
                Some((msg, at)) if at.elapsed() < Duration::from_secs(3) => format!(" | {msg}"),
                _ => {
                    flash_notice = None;
                    String::new()
                }
            };
            window.set_title(&format!(
                "MeshDesk 远控 ({}×{}){badges} | {net_info} | {current_fps}帧 | 丢帧:{dropped}{notice} | 右Ctrl+1..4切屏/S截图/V仅观看/M静音/Esc退出",
                width, height
            ));
        }

        window
            .update_with_buffer(&framebuffer, width, height)
            .context("failed to present framebuffer")?;

        if !view_only && !window.is_key_down(Key::RightCtrl) {
            forward_window_inputs(
                &window,
                width,
                height,
                &mut last_mouse,
                &mut last_buttons,
                &mut last_keys,
                &ctrl_tx,
            );
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
    Ok(())
}

/// 独立 QUIC 文件传输模式（`--send-file` / `--pull-file` / `--list-remote-files`）。
pub async fn run_file_transfer_mode(cfg: ClientRuntimeConfig) -> Result<()> {
    let transport_cfg = TransportConfig {
        key_path: Some(cfg.key_path.clone()),
        relay_url: cfg.relay_url.clone(),
        enable_n0_discovery: cfg.enable_n0_discovery,
        alpns: vec![],
    };

    let endpoint = bind_endpoint(&transport_cfg).await?;
    endpoint.online().await;

    let target = resolve_target_addr(
        cfg.ticket.as_deref(),
        cfg.peer_id.as_deref(),
        cfg.relay_url.as_ref(),
    )?;

    let conn = endpoint
        .connect(target, ALPN_FILE)
        .await
        .context("failed to connect to remote meshdesk file service")?;
    let path = inspect_active_path(&conn);
    println!("Connected file channel | path={path}");

    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .context("failed to open file transfer bi-stream")?;

    if cfg.list_remote_files {
        write_frame(
            &mut send,
            &FileRequest::List {
                access_token: cfg.access_token.clone(),
            },
        )
        .await?;
        let _ = send.finish();

        match read_frame::<_, FileResponse>(&mut recv).await? {
            Some(FileResponse::ListResult { dir, files }) => {
                println!("Remote shared directory: {dir}");
                if files.is_empty() {
                    println!("  (empty)");
                } else {
                    for f in files {
                        println!("  {:>12}  {}", format_bytes(f.size), f.name);
                    }
                }
            }
            Some(FileResponse::Error { message }) => bail!("host error: {message}"),
            other => bail!("unexpected response: {other:?}"),
        }
    } else if let Some(local_path) = cfg.send_file {
        let mut file = tokio::fs::File::open(&local_path)
            .await
            .with_context(|| format!("failed to open local file {}", local_path.display()))?;
        let meta = file.metadata().await?;
        if !meta.is_file() {
            bail!("{} is not a regular file", local_path.display());
        }
        let total_size = meta.len();
        let filename = match cfg.remote_name {
            Some(name) => name,
            None => local_path
                .file_name()
                .and_then(|n| n.to_str())
                .context("invalid local filename")?
                .to_string(),
        };

        write_frame(
            &mut send,
            &FileRequest::Push {
                filename: filename.clone(),
                size: total_size,
                access_token: cfg.access_token.clone(),
            },
        )
        .await?;

        match read_frame::<_, FileResponse>(&mut recv).await? {
            Some(FileResponse::Ready) => {}
            Some(FileResponse::Error { message }) => bail!("host rejected upload: {message}"),
            other => bail!("unexpected response before upload: {other:?}"),
        }

        let start = Instant::now();
        let mut last_report = Instant::now();
        let mut buf = vec![0u8; FILE_CHUNK_SIZE];
        let mut sent = 0u64;
        let mut hasher = Crc32::new();

        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            send.write_all(&buf[..n]).await?;
            hasher.update(&buf[..n]);
            sent += n as u64;

            if last_report.elapsed() >= Duration::from_millis(500) {
                let pct = if total_size > 0 {
                    (sent as f64 / total_size as f64) * 100.0
                } else {
                    100.0
                };
                let mbps = (sent as f64 / (1024.0 * 1024.0))
                    / start.elapsed().as_secs_f64().max(0.001);
                eprint!(
                    "\rUploading {} : {}/{} ({:.1}%) @ {:.2} MiB/s",
                    filename,
                    format_bytes(sent),
                    format_bytes(total_size),
                    pct,
                    mbps
                );
                let _ = std::io::stderr().flush();
                last_report = Instant::now();
            }
        }
        let _ = send.finish();
        let local_crc = hasher.finalize();

        match read_frame::<_, FileResponse>(&mut recv).await? {
            Some(FileResponse::Done {
                bytes,
                crc32,
                saved_name,
            }) => {
                let elapsed = start.elapsed().as_secs_f64().max(0.001);
                let mbps = (bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                if crc32 != local_crc {
                    bail!("CRC32 mismatch! local={local_crc:08x}, remote={crc32:08x}");
                }
                eprintln!();
                println!(
                    "Upload complete: {} ({}) in {:.2}s ({:.2} MiB/s, crc32={:08x})",
                    saved_name.unwrap_or(filename),
                    format_bytes(bytes),
                    elapsed,
                    mbps,
                    crc32
                );
            }
            Some(FileResponse::Error { message }) => bail!("host upload error: {message}"),
            other => bail!("unexpected upload completion response: {other:?}"),
        }
    } else if let Some(remote_name) = cfg.pull_file {
        write_frame(
            &mut send,
            &FileRequest::Pull {
                filename: remote_name.clone(),
                access_token: cfg.access_token.clone(),
            },
        )
        .await?;
        let _ = send.finish();

        let (confirmed_name, total_size) = match read_frame::<_, FileResponse>(&mut recv).await? {
            Some(FileResponse::FileMeta { filename, size }) => (filename, size),
            Some(FileResponse::Error { message }) => bail!("host rejected download: {message}"),
            other => bail!("unexpected response before download: {other:?}"),
        };

        let dest_path = cfg.out.unwrap_or_else(|| PathBuf::from(&confirmed_name));
        let part_path = PathBuf::from(format!("{}.meshdesk.part", dest_path.display()));
        let mut file = tokio::fs::File::create(&part_path)
            .await
            .with_context(|| format!("failed to create local file {}", part_path.display()))?;

        let start = Instant::now();
        let mut last_report = Instant::now();
        let mut buf = vec![0u8; FILE_CHUNK_SIZE];
        let mut remaining = total_size;
        let mut received = 0u64;
        let mut hasher = Crc32::new();

        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            match recv.read(&mut buf[..to_read]).await? {
                Some(n) if n > 0 => {
                    file.write_all(&buf[..n]).await?;
                    hasher.update(&buf[..n]);
                    received += n as u64;
                    remaining -= n as u64;
                    if last_report.elapsed() >= Duration::from_millis(500) {
                        let pct = if total_size > 0 {
                            (received as f64 / total_size as f64) * 100.0
                        } else {
                            100.0
                        };
                        let mbps = (received as f64 / (1024.0 * 1024.0))
                            / start.elapsed().as_secs_f64().max(0.001);
                        eprint!(
                            "\rDownloading {} : {}/{} ({:.1}%) @ {:.2} MiB/s",
                            confirmed_name,
                            format_bytes(received),
                            format_bytes(total_size),
                            pct,
                            mbps
                        );
                        let _ = std::io::stderr().flush();
                        last_report = Instant::now();
                    }
                }
                _ => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&part_path).await;
                    bail!("unexpected EOF after {received}/{total_size} bytes");
                }
            }
        }
        file.flush().await?;
        drop(file);
        let local_crc = hasher.finalize();

        match read_frame::<_, FileResponse>(&mut recv).await? {
            Some(FileResponse::Done { bytes, crc32, .. }) => {
                if crc32 != local_crc {
                    let _ = tokio::fs::remove_file(&part_path).await;
                    bail!("CRC32 mismatch! local={local_crc:08x}, remote={crc32:08x}");
                }
                tokio::fs::rename(&part_path, &dest_path).await?;
                let elapsed = start.elapsed().as_secs_f64().max(0.001);
                let mbps = (bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                eprintln!();
                println!(
                    "Download complete: {} ({}) in {:.2}s ({:.2} MiB/s, crc32={:08x})",
                    dest_path.display(),
                    format_bytes(bytes),
                    elapsed,
                    mbps,
                    crc32
                );
            }
            Some(FileResponse::Error { message }) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                bail!("host download error: {message}");
            }
            other => {
                let _ = tokio::fs::remove_file(&part_path).await;
                bail!("unexpected download completion response: {other:?}");
            }
        }
    }

    conn.close(0u32.into(), b"file transfer done");
    endpoint.close().await;
    Ok(())
}

/// 网络连通性与打洞诊断模式（`--ping-only` / `--interactive`）。
pub async fn run_diagnostic_mode(cfg: ClientRuntimeConfig) -> Result<()> {
    let transport_cfg = TransportConfig {
        key_path: Some(cfg.key_path.clone()),
        relay_url: cfg.relay_url.clone(),
        enable_n0_discovery: cfg.enable_n0_discovery,
        alpns: vec![],
    };

    let endpoint = bind_endpoint(&transport_cfg).await?;
    endpoint.online().await;

    let my_id = endpoint.id();
    info!(%my_id, "meshdesk online (diagnostic mode)");

    let target = resolve_target_addr(
        cfg.ticket.as_deref(),
        cfg.peer_id.as_deref(),
        cfg.relay_url.as_ref(),
    )?;

    let connect_start = Instant::now();
    let conn = endpoint
        .connect(target, ALPN)
        .await
        .context("failed to connect to remote meshdesk peer")?;

    let initial_path = inspect_active_path(&conn);
    println!(
        "Connected in {:.1}ms | local={}/{} | local_id={my_id} | path={initial_path}",
        connect_start.elapsed().as_secs_f64() * 1000.0,
        std::env::consts::OS,
        std::env::consts::ARCH,
    );

    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .context("failed to open control bi-stream")?;
    let mut last_kind = initial_path.kind;

    if cfg.interactive {
        println!("Interactive echo mode. Type a line and press Enter (Ctrl+D to quit):");
        let stdin = BufReader::new(tokio::io::stdin());
        let mut lines = stdin.lines();
        let mut seq = 1u64;

        while let Some(line) = lines.next_line().await? {
            let t0 = Instant::now();
            write_frame(
                &mut send,
                &ControlMessage::Ping {
                    seq,
                    sent_at_us: now_us(),
                    payload: line,
                },
            )
            .await?;

            match read_frame::<_, ControlMessage>(&mut recv).await? {
                Some(ControlMessage::Pong {
                    seq: rseq,
                    payload,
                    host_note,
                    ..
                }) => {
                    let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let path = inspect_active_path(&conn);
                    if path.kind != last_kind {
                        println!(">>> PATH SWITCHED: {last_kind} -> {} ({path})", path.kind);
                        last_kind = path.kind;
                    }
                    println!(
                        "[#{rseq}] echo={payload:?} | app_rtt={rtt_ms:.2}ms | client_path={path} | {host_note}"
                    );
                }
                Some(other) => bail!("unexpected response: {other:?}"),
                None => break,
            }
            seq += 1;
        }
    } else {
        let interval = Duration::from_millis(cfg.interval_ms);
        let mut seq = 1u64;

        loop {
            let t0 = Instant::now();
            write_frame(
                &mut send,
                &ControlMessage::Ping {
                    seq,
                    sent_at_us: now_us(),
                    payload: format!("ping-{seq}"),
                },
            )
            .await?;

            match read_frame::<_, ControlMessage>(&mut recv).await? {
                Some(ControlMessage::Pong {
                    seq: rseq,
                    host_note,
                    ..
                }) => {
                    let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let path = inspect_active_path(&conn);
                    if path.kind != last_kind {
                        if path.kind == ActivePathKind::Direct {
                            println!(">>> HOLE PUNCH UPGRADE: {last_kind} -> DIRECT ({path})");
                        } else {
                            println!(">>> PATH SWITCHED: {last_kind} -> {} ({path})", path.kind);
                        }
                        last_kind = path.kind;
                    }
                    println!(
                        "[#{rseq}] app_rtt={rtt_ms:.2}ms | client_path={path} | {host_note}"
                    );
                }
                Some(other) => bail!("unexpected response: {other:?}"),
                None => break,
            }

            if cfg.count > 0 && seq >= cfg.count {
                break;
            }
            seq += 1;
            tokio::time::sleep(interval).await;
        }
    }

    let _ = send.finish();
    conn.close(0u32.into(), b"done");
    endpoint.close().await;
    Ok(())
}

fn forward_window_inputs(
    window: &Window,
    buf_w: usize,
    buf_h: usize,
    last_mouse: &mut Option<(f32, f32)>,
    last_buttons: &mut [bool; 3],
    last_keys: &mut HashSet<Key>,
    ctrl_tx: &mpsc::Sender<ControlMessage>,
) {
    if let Some((mx, my)) = window.get_mouse_pos(MouseMode::Clamp) {
        let nx = (mx / (buf_w.max(1) as f32)).clamp(0.0, 1.0);
        let ny = (my / (buf_h.max(1) as f32)).clamp(0.0, 1.0);
        let moved = match *last_mouse {
            Some((px, py)) => (nx - px).abs() > 0.0005 || (ny - py).abs() > 0.0005,
            None => true,
        };
        if moved {
            *last_mouse = Some((nx, ny));
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::MouseMove {
                x: nx,
                y: ny,
            }));
        }
    }

    let buttons = [
        (MouseButton::Left, MouseButtonKind::Left),
        (MouseButton::Right, MouseButtonKind::Right),
        (MouseButton::Middle, MouseButtonKind::Middle),
    ];
    for (idx, (mb, kind)) in buttons.iter().enumerate() {
        let down = window.get_mouse_down(*mb);
        if down != last_buttons[idx] {
            last_buttons[idx] = down;
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::MouseButton {
                button: *kind,
                pressed: down,
            }));
        }
    }

    if let Some((sx, sy)) = window.get_scroll_wheel() {
        let dx = sx.round() as i32;
        let dy = sy.round() as i32;
        if dx != 0 || dy != 0 {
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::MouseWheel { dx, dy }));
        }
    }

    let current_keys: HashSet<Key> = window.get_keys().into_iter().collect();
    for key in current_keys.difference(last_keys) {
        if let Some(code) = map_minifb_key(*key) {
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::Key {
                key: code,
                pressed: true,
            }));
        }
    }
    for key in last_keys.difference(&current_keys) {
        if let Some(code) = map_minifb_key(*key) {
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::Key {
                key: code,
                pressed: false,
            }));
        }
    }
    *last_keys = current_keys;
}

fn map_minifb_key(key: Key) -> Option<KeyCode> {
    Some(match key {
        Key::A => KeyCode::Char('a'),
        Key::B => KeyCode::Char('b'),
        Key::C => KeyCode::Char('c'),
        Key::D => KeyCode::Char('d'),
        Key::E => KeyCode::Char('e'),
        Key::F => KeyCode::Char('f'),
        Key::G => KeyCode::Char('g'),
        Key::H => KeyCode::Char('h'),
        Key::I => KeyCode::Char('i'),
        Key::J => KeyCode::Char('j'),
        Key::K => KeyCode::Char('k'),
        Key::L => KeyCode::Char('l'),
        Key::M => KeyCode::Char('m'),
        Key::N => KeyCode::Char('n'),
        Key::O => KeyCode::Char('o'),
        Key::P => KeyCode::Char('p'),
        Key::Q => KeyCode::Char('q'),
        Key::R => KeyCode::Char('r'),
        Key::S => KeyCode::Char('s'),
        Key::T => KeyCode::Char('t'),
        Key::U => KeyCode::Char('u'),
        Key::V => KeyCode::Char('v'),
        Key::W => KeyCode::Char('w'),
        Key::X => KeyCode::Char('x'),
        Key::Y => KeyCode::Char('y'),
        Key::Z => KeyCode::Char('z'),
        Key::Key0 => KeyCode::Char('0'),
        Key::Key1 => KeyCode::Char('1'),
        Key::Key2 => KeyCode::Char('2'),
        Key::Key3 => KeyCode::Char('3'),
        Key::Key4 => KeyCode::Char('4'),
        Key::Key5 => KeyCode::Char('5'),
        Key::Key6 => KeyCode::Char('6'),
        Key::Key7 => KeyCode::Char('7'),
        Key::Key8 => KeyCode::Char('8'),
        Key::Key9 => KeyCode::Char('9'),
        Key::Minus => KeyCode::Char('-'),
        Key::Equal => KeyCode::Char('='),
        Key::LeftBracket => KeyCode::Char('['),
        Key::RightBracket => KeyCode::Char(']'),
        Key::Backslash => KeyCode::Char('\\'),
        Key::Semicolon => KeyCode::Char(';'),
        Key::Apostrophe => KeyCode::Char('\''),
        Key::Comma => KeyCode::Char(','),
        Key::Period => KeyCode::Char('.'),
        Key::Slash => KeyCode::Char('/'),
        Key::Backquote => KeyCode::Char('`'),
        Key::Enter => KeyCode::Enter,
        Key::Tab => KeyCode::Tab,
        Key::Backspace => KeyCode::Backspace,
        Key::Escape => KeyCode::Escape,
        Key::Space => KeyCode::Space,
        Key::Left => KeyCode::Left,
        Key::Right => KeyCode::Right,
        Key::Up => KeyCode::Up,
        Key::Down => KeyCode::Down,
        Key::Home => KeyCode::Home,
        Key::End => KeyCode::End,
        Key::PageUp => KeyCode::PageUp,
        Key::PageDown => KeyCode::PageDown,
        Key::Delete => KeyCode::Delete,
        Key::LeftShift | Key::RightShift => KeyCode::Shift,
        Key::LeftCtrl | Key::RightCtrl => KeyCode::Control,
        Key::LeftAlt | Key::RightAlt => KeyCode::Alt,
        Key::LeftSuper | Key::RightSuper => KeyCode::Meta,
        Key::F1 => KeyCode::F(1),
        Key::F2 => KeyCode::F(2),
        Key::F3 => KeyCode::F(3),
        Key::F4 => KeyCode::F(4),
        Key::F5 => KeyCode::F(5),
        Key::F6 => KeyCode::F(6),
        Key::F7 => KeyCode::F(7),
        Key::F8 => KeyCode::F(8),
        Key::F9 => KeyCode::F(9),
        Key::F10 => KeyCode::F(10),
        Key::F11 => KeyCode::F(11),
        Key::F12 => KeyCode::F(12),
        _ => return None,
    })
}
