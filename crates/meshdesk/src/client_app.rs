use std::collections::HashSet;
use std::io::Write;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use arboard::Clipboard;
use bytes::Bytes;
use meshdesk_media::{
    abr::{AudioAutoMuteAction, AudioAutoMuteGuard},
    audio::{AudioRingBuffer, decode_ima_adpcm_mono, spawn_audio_playback_thread},
    clipboard::ClipboardState,
    codec::{
        DecodedDisplayFrame, H264Decoder, RecoveryDecision, VideoRecoveryTracker, VideoWatchdog,
        WatchdogAction,
    },
    convert::ColorSpace,
    freshness::FreshnessSlot,
    input::{
        CrossPlatformKeyMapper, KeymapMode, MouseCoalescer, ScaleFilter, ScrollNormalizer,
        ViewScaleMode, blit_xrgb_to_surface_with_filter, compute_dynamic_encode_width,
        compute_initial_fitted_logical_size, compute_snapped_logical_size, hid,
        map_viewport_cursor_to_normalized_with_mode,
    },
};
use meshdesk_proto::{
    ALPN, ALPN_AUDIO, ALPN_FILE, AUDIO_CODEC_ADPCM_IMA, AudioStartRequest, AudioStartResponse,
    ControlMessage, DISPLAY_PROTOCOL_V1_VIEWPORT, DISPLAY_PROTOCOL_V2_HOST_MODE, HostDesktopState,
    INPUT_PROTOCOL_V2_SCANCODE, InputEvent, KeyCode, MouseButtonKind, PlatformOs,
    RemoteDisplayModeInfo, VideoFrameHeader, read_audio_frame, read_frame, read_video_frame,
    write_frame,
};
use meshdesk_transport::{
    TransportConfig, bind_endpoint,
    path::{ActivePathKind, inspect_active_path},
    resolve_target_addr,
    storage::{StorageGovernance, StoragePolicy},
};
use softbuffer::{Context as SoftbufferContext, Surface as SoftbufferSurface};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode as WinitKeyCode, ModifiersState, PhysicalKey};
use winit::window::{Window, WindowId};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{Semaphore, mpsc};
use tracing::{debug, info, warn};

use crate::connect_diag::{ConnectStage, DiagnosedError, StageTimings, classify_error};
use crate::host_service::{HostRuntimeConfig, print_host_banner, spawn_host_router};

const ONLINE_TIMEOUT: Duration = Duration::from_secs(8);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const VIDEO_READ_TIMEOUT: Duration = Duration::from_millis(1500);
const CTRL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const WATCHDOG_TICK_INTERVAL: Duration = Duration::from_millis(500);
use crate::remote_client::{
    IrohRemoteClient, PeerTarget, PullDestination, RemoteClient, TransferProgress,
};
use crate::runtime_config::{
    DiagnosticJob, DiagnosticMode, FileTransferAction, FileTransferJob, RemoteSessionSpec,
    parse_resolution_preset,
};

struct RawEncodedVideo {
    header: VideoFrameHeader,
    payload: Bytes,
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
    let storage = StorageGovernance::new(StoragePolicy::for_screenshots(max_screenshots_mb));
    let shots_dir = storage.screenshots_dir();
    let _ = std::fs::create_dir_all(shots_dir);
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
        out.resize(out.len() + pad, 0);
    }

    let mut f = std::fs::File::create(&filename)
        .with_context(|| format!("failed to create screenshot {}", filename.display()))?;
    f.write_all(&out)?;
    drop(f);
    storage.prune_screenshots();
    Ok(filename)
}

/// 本地远控热键修饰键：macOS 使用右 Option（MacBook 无右 Ctrl），Windows/Linux 使用右 Ctrl。
fn is_hotkey_modifier_key(code: WinitKeyCode) -> bool {
    #[cfg(target_os = "macos")]
    {
        code == WinitKeyCode::AltRight
    }
    #[cfg(not(target_os = "macos"))]
    {
        code == WinitKeyCode::ControlRight
    }
}

fn hotkey_modifier_label() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "右Option"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "右Ctrl"
    }
}

#[derive(Default)]
struct ClientInputState {
    mouse: MouseCoalescer,
    scroll: ScrollNormalizer,
    buttons: [bool; 3],
    pressed_remote_keys: HashSet<KeyCode>,
    pressed_remote_hids: HashSet<u16>,
}

impl ClientInputState {
    /// 切入仅观看模式、窗口失焦或切换键位模式时自动释放所有已按下的远端键鼠，避免被控端卡键。
    fn release_all(&mut self, prio_tx: &mpsc::Sender<ControlMessage>, supports_v2: bool) {
        let had_held = self.buttons.iter().any(|&b| b)
            || !self.pressed_remote_keys.is_empty()
            || !self.pressed_remote_hids.is_empty();
        let kinds = [
            MouseButtonKind::Left,
            MouseButtonKind::Right,
            MouseButtonKind::Middle,
        ];
        for (idx, kind) in kinds.iter().enumerate() {
            if self.buttons[idx] {
                self.buttons[idx] = false;
                let _ = prio_tx.try_send(ControlMessage::Input(InputEvent::MouseButton {
                    button: *kind,
                    pressed: false,
                }));
            }
        }
        let mut regular_hids = Vec::new();
        let mut mod_hids = Vec::new();
        for code in self.pressed_remote_hids.drain() {
            if hid::is_modifier(code) {
                mod_hids.push(code);
            } else {
                regular_hids.push(code);
            }
        }
        if supports_v2 {
            for code in regular_hids.into_iter().chain(mod_hids) {
                let _ = prio_tx.try_send(ControlMessage::Input(InputEvent::PhysicalKey {
                    hid: code,
                    pressed: false,
                    fallback: hid::to_keycode(code),
                }));
            }
        }
        for code in self.pressed_remote_keys.drain() {
            let _ = prio_tx.try_send(ControlMessage::Input(InputEvent::Key {
                key: code,
                pressed: false,
            }));
        }
        if supports_v2 && had_held {
            let _ = prio_tx.try_send(ControlMessage::Input(InputEvent::ReleaseAll));
        }
        self.mouse.reset();
        self.scroll.reset();
    }

    /// 当 OS 拦截快捷键（如 Cmd+Tab / Alt+Tab / Win+L）吞掉修饰键抬起事件时，依据 `ModifiersChanged` 自动回收悬空修饰键。
    fn reconcile_modifiers(
        &mut self,
        state: ModifiersState,
        mapper: CrossPlatformKeyMapper,
        prio_tx: &mpsc::Sender<ControlMessage>,
        supports_v2: bool,
    ) {
        let release_pair = [
            (!state.shift_key(), hid::SHIFT_LEFT, hid::SHIFT_RIGHT, KeyCode::Shift),
            (!state.control_key(), hid::CONTROL_LEFT, hid::CONTROL_RIGHT, KeyCode::Control),
            (!state.alt_key(), hid::ALT_LEFT, hid::ALT_RIGHT, KeyCode::Alt),
            (!state.super_key(), hid::SUPER_LEFT, hid::SUPER_RIGHT, KeyCode::Meta),
        ];
        for (is_up, left_hid, right_hid, legacy_key) in release_pair {
            if !is_up {
                continue;
            }
            if supports_v2 {
                for raw_hid in [left_hid, right_hid] {
                    let remote_hid = mapper.map_hid(raw_hid);
                    if self.pressed_remote_hids.remove(&remote_hid) {
                        let _ = prio_tx.try_send(ControlMessage::Input(InputEvent::PhysicalKey {
                            hid: remote_hid,
                            pressed: false,
                            fallback: hid::to_keycode(remote_hid),
                        }));
                    }
                }
            }
            let remote_key = mapper.map_key(legacy_key);
            if self.pressed_remote_keys.remove(&remote_key) {
                let _ = prio_tx.try_send(ControlMessage::Input(InputEvent::Key {
                    key: remote_key,
                    pressed: false,
                }));
            }
        }
    }
}

/// 启动实时远控桌面窗口；当 `host_service` 为 `Some` 时，同时在同一节点上提供本机被控服务（双向互控）。
pub fn run_remote_desktop_gui(
    cfg: RemoteSessionSpec,
    host_service: Option<HostRuntimeConfig>,
) -> Result<()> {
    let relay_url = cfg.parsed_relay_url()?;
    let display_slot = FreshnessSlot::<DecodedDisplayFrame>::shared();
    let recycle_slot = FreshnessSlot::<Vec<u32>>::shared();
    let encoded_slot = FreshnessSlot::<RawEncodedVideo>::shared();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let manual_muted_flag = Arc::new(AtomicBool::new(false));
    let auto_muted_flag = Arc::new(AtomicBool::new(false));
    let effective_muted_flag = Arc::new(AtomicBool::new(false));
    let decoder_reset_flag = Arc::new(AtomicBool::new(false));
    let decoder_awaiting_idr = Arc::new(AtomicBool::new(true));
    let app_epoch = Instant::now();
    let last_user_input_ms = Arc::new(AtomicU64::new(0));
    let host_desktop_locked = Arc::new(AtomicBool::new(false));
    let manual_reconnect_flag = Arc::new(AtomicBool::new(false));
    let status_text = Arc::new(Mutex::new("正在连接...".to_string()));
    let remote_host_os = Arc::new(Mutex::new(PlatformOs::Unknown));
    let remote_input_proto_ver = Arc::new(AtomicU8::new(0));
    let remote_display_proto_ver = Arc::new(AtomicU8::new(0));
    let remote_capture_size = Arc::new(Mutex::new((0u16, 0u16)));
    let remote_available_modes: Arc<Mutex<Vec<RemoteDisplayModeInfo>>> = Arc::new(Mutex::new(Vec::new()));
    let shared_notice: Arc<Mutex<Option<(String, Instant)>>> = Arc::new(Mutex::new(None));
    let live_fps = Arc::new(AtomicU32::new(0));
    let video_rtt_ms = Arc::new(AtomicU32::new(0));
    let clipboard_state = ClipboardState::shared();
    // 高优先级控制信令通道（IDR 请求、切屏、剪贴板）与高频输入事件通道物理隔离，避免鼠标移动洪泛挤丢关键帧请求
    let (prio_tx, mut prio_rx) = mpsc::channel::<ControlMessage>(64);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlMessage>(256);
    let (drop_tx, mut drop_rx) = mpsc::channel::<PathBuf>(16);
    let dual_mode = host_service.is_some();

    let audio_ring = if cfg.enable_audio {
        match spawn_audio_playback_thread(Arc::clone(&stop_flag), Arc::clone(&effective_muted_flag)) {
            Ok(ring) => Some(ring),
            Err(err) => {
                warn!(%err, "client audio playback unavailable; continuing without audio");
                None
            }
        }
    } else {
        None
    };

    // 1) 独立解码线程（含参考帧连续性门控、节流 IDR 恢复闭环与零分配帧缓冲回收复用）
    let dec_stop = Arc::clone(&stop_flag);
    let dec_in = Arc::clone(&encoded_slot);
    let dec_out = Arc::clone(&display_slot);
    let dec_recycle = Arc::clone(&recycle_slot);
    let dec_reset = Arc::clone(&decoder_reset_flag);
    let dec_awaiting = Arc::clone(&decoder_awaiting_idr);
    let dec_ctrl = prio_tx.clone();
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
            let mut recovery = VideoRecoveryTracker::default();
            while !dec_stop.load(Ordering::Relaxed) {
                if dec_reset.swap(false, Ordering::Relaxed) {
                    recovery.reset();
                    dec_awaiting.store(true, Ordering::Relaxed);
                }
                let Some(pkt) = dec_in.wait_take_timeout(Duration::from_millis(50)) else {
                    continue;
                };
                match recovery.on_frame(pkt.header.frame_id, pkt.header.is_keyframe(), Instant::now())
                {
                    RecoveryDecision::DropStale => continue,
                    RecoveryDecision::DropAwaitIdr { request_idr } => {
                        dec_awaiting.store(recovery.is_awaiting_keyframe(), Ordering::Relaxed);
                        if request_idr {
                            debug!(frame_id = pkt.header.frame_id, "frame gap detected; requesting IDR");
                            let _ = dec_ctrl.try_send(ControlMessage::RequestKeyframe);
                        }
                        continue;
                    }
                    RecoveryDecision::Decode => {
                        dec_awaiting.store(recovery.is_awaiting_keyframe(), Ordering::Relaxed);
                    }
                }
                let color_space = if pkt.header.is_bt709_full() {
                    ColorSpace::Bt709Full
                } else {
                    ColorSpace::Bt601Studio
                };
                let reuse_buf = dec_recycle.try_take().unwrap_or_default();
                match decoder.decode_to_display_with_color_into(
                    pkt.header.frame_id,
                    pkt.header.pts_us,
                    &pkt.payload,
                    color_space,
                    reuse_buf,
                ) {
                    Ok(Some(frame)) => {
                        dec_out.push(frame);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let req = recovery.on_decode_error(Instant::now());
                        dec_awaiting.store(recovery.is_awaiting_keyframe(), Ordering::Relaxed);
                        debug!(%err, request_idr = req, "H.264 decode error");
                        if req {
                            let _ = dec_ctrl.try_send(ControlMessage::RequestKeyframe);
                        }
                    }
                }
            }
        })
        .context("failed to spawn decoder thread")?;

    // 2) 本地剪贴板轮询线程
    if cfg.enable_clipboard {
        let clip_stop = Arc::clone(&stop_flag);
        let clip_state = Arc::clone(&clipboard_state);
        let clip_tx = prio_tx.clone();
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
    let net_status = Arc::clone(&status_text);
    let net_host_os = Arc::clone(&remote_host_os);
    let net_input_proto_ver = Arc::clone(&remote_input_proto_ver);
    let net_display_proto_ver = Arc::clone(&remote_display_proto_ver);
    let net_capture_size = Arc::clone(&remote_capture_size);
    let net_available_modes = Arc::clone(&remote_available_modes);
    let net_notice = Arc::clone(&shared_notice);
    let net_fps = Arc::clone(&live_fps);
    let net_video_rtt_ms = Arc::clone(&video_rtt_ms);
    let net_clip = Arc::clone(&clipboard_state);
    let net_audio_ring = audio_ring.clone();
    let net_manual_muted = Arc::clone(&manual_muted_flag);
    let net_auto_muted = Arc::clone(&auto_muted_flag);
    let net_effective_muted = Arc::clone(&effective_muted_flag);
    let net_dec_reset = Arc::clone(&decoder_reset_flag);
    let net_awaiting_idr = Arc::clone(&decoder_awaiting_idr);
    let net_last_input_ms = Arc::clone(&last_user_input_ms);
    let net_host_locked = Arc::clone(&host_desktop_locked);
    let net_manual_reconnect = Arc::clone(&manual_reconnect_flag);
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
                    relay_url: relay_url.clone(),
                    enable_n0_discovery: net_cfg.enable_n0_discovery,
                    alpns,
                };

                let endpoint = match bind_endpoint(&transport_cfg).await {
                    Ok(ep) => ep,
                    Err(err) => {
                        let diag = classify_error(ConnectStage::EndpointInit, &format!("{err:#}"));
                        warn!(%err, kind = ?diag.kind, "failed to bind iroh endpoint");
                        if let Ok(mut s) = net_status.lock() {
                            *s = diag.format_for_title();
                        }
                        eprintln!("{}", diag.to_stderr_line());
                        net_stop.store(true, Ordering::Relaxed);
                        return;
                    }
                };
                let online_t0 = Instant::now();
                let relay_online_ms = match tokio::time::timeout(ONLINE_TIMEOUT, endpoint.online()).await {
                    Ok(()) => Some(online_t0.elapsed().as_millis() as u64),
                    Err(_) => {
                        let diag = classify_error(
                            ConnectStage::RelayOnline,
                            "relay online timed out after 8s",
                        );
                        warn!(kind = ?diag.kind, "endpoint.online() timed out; attempting direct/cached connect");
                        if let Ok(mut s) = net_status.lock() {
                            *s = diag.format_for_title();
                        }
                        None
                    }
                };
                let my_id = endpoint.id();
                info!(
                    %my_id,
                    dual_mode = host_service.is_some(),
                    relay_online_ms = ?relay_online_ms,
                    "meshdesk endpoint ready"
                );

                // 若启用双端模式，在同一 Endpoint 上同步启动本机被控服务
                let host_router = if let Some(hcfg) = host_service {
                    print_host_banner(
                        &endpoint,
                        relay_url.as_ref(),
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
                    relay_url.as_ref(),
                ) {
                    Ok(t) => t,
                    Err(err) => {
                        let diag = classify_error(ConnectStage::EndpointInit, &format!("{err:#}"));
                        warn!(%err, kind = ?diag.kind, "invalid target peer/ticket");
                        if let Ok(mut s) = net_status.lock() {
                            *s = diag.format_for_title();
                        }
                        eprintln!("{}", diag.to_stderr_line());
                        net_stop.store(true, Ordering::Relaxed);
                        if let Some(router) = host_router {
                            let _ = router.shutdown().await;
                        }
                        endpoint.close().await;
                        return;
                    }
                };

                let drop_client = IrohRemoteClient::with_video_rtt(
                    endpoint.clone(),
                    Arc::clone(&net_video_rtt_ms),
                );
                let drop_target = PeerTarget {
                    addr: target.clone(),
                    access_token: net_cfg.access_token.clone(),
                    timeout: None,
                };
                let drop_notice = Arc::clone(&net_notice);
                let drop_stop = Arc::clone(&net_stop);
                let drop_upload_task = tokio::spawn(async move {
                    while !drop_stop.load(Ordering::Relaxed) {
                        let Some(local_path) = drop_rx.recv().await else {
                            break;
                        };
                        let label = local_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .filter(|n| !n.is_empty())
                            .map(String::from)
                            .unwrap_or_else(|| local_path.display().to_string());
                        let is_dir = local_path.is_dir();
                        if let Ok(mut n) = drop_notice.lock() {
                            *n = Some((format!("开始上传: {label}"), Instant::now()));
                        }
                        let prog_notice = Arc::clone(&drop_notice);
                        let prog_label = label.clone();
                        let progress_cb = Arc::new(move |p: TransferProgress| {
                            let pct = if p.total_bytes > 0 {
                                ((p.transferred_bytes as f64 / p.total_bytes as f64) * 100.0)
                                    .round() as u32
                            } else {
                                100
                            };
                            if let Ok(mut n) = prog_notice.lock() {
                                *n = Some((format!("上传中: {prog_label} ({pct}%)"), Instant::now()));
                            }
                        });
                        match drop_client
                            .push_path(&drop_target, &local_path, None, Some(progress_cb))
                            .await
                        {
                            Ok(receipt) => {
                                let msg = if is_dir {
                                    format!(
                                        "已上传目录: {} ({}个文件, {})",
                                        label,
                                        receipt.files_transferred,
                                        format_bytes(receipt.total_bytes)
                                    )
                                } else if receipt.resumed_bytes > 0 {
                                    format!(
                                        "已续传: {} ({})",
                                        label,
                                        format_bytes(receipt.total_bytes)
                                    )
                                } else {
                                    format!(
                                        "已上传: {} ({})",
                                        label,
                                        format_bytes(receipt.total_bytes)
                                    )
                                };
                                info!(
                                    path = %local_path.display(),
                                    files = receipt.files_transferred,
                                    bytes = receipt.total_bytes,
                                    resumed_bytes = receipt.resumed_bytes,
                                    "viewer drag-and-drop upload complete"
                                );
                                if let Ok(mut n) = drop_notice.lock() {
                                    *n = Some((msg, Instant::now()));
                                }
                            }
                            Err(err) => {
                                warn!(
                                    path = %local_path.display(),
                                    %err,
                                    "viewer drag-and-drop upload failed"
                                );
                                if let Ok(mut n) = drop_notice.lock() {
                                    *n = Some((format!("上传失败({label}): {err}"), Instant::now()));
                                }
                            }
                        }
                    }
                });

                let mut backoff_secs = 1u64;

                while !net_stop.load(Ordering::Relaxed) {
                    if let Ok(mut s) = net_status.lock() {
                        *s = "正在握手连接...".to_string();
                    }

                    let connect_t0 = Instant::now();
                    let conn = match tokio::time::timeout(
                        CONNECT_TIMEOUT,
                        endpoint.connect(target.clone(), ALPN),
                    )
                    .await
                    {
                        Ok(Ok(c)) => {
                            backoff_secs = 1;
                            c
                        }
                        Ok(Err(err)) => {
                            let diag = classify_error(ConnectStage::QuicConnect, &format!("{err:#}"));
                            warn!(%err, kind = ?diag.kind, "connect failed");
                            if !net_cfg.auto_reconnect {
                                if let Ok(mut s) = net_status.lock() {
                                    *s = diag.format_for_title();
                                }
                                eprintln!("{}", diag.to_stderr_line());
                                net_stop.store(true, Ordering::Relaxed);
                                break;
                            }
                            if let Ok(mut s) = net_status.lock() {
                                *s = format!("{} · {backoff_secs}秒后重连", diag.format_for_title());
                            }
                            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                            backoff_secs = (backoff_secs * 2).min(10);
                            continue;
                        }
                        Err(_) => {
                            let diag = classify_error(
                                ConnectStage::QuicConnect,
                                "QUIC handshake timed out after 12s",
                            );
                            warn!(kind = ?diag.kind, "connect timed out");
                            if !net_cfg.auto_reconnect {
                                if let Ok(mut s) = net_status.lock() {
                                    *s = diag.format_for_title();
                                }
                                eprintln!("{}", diag.to_stderr_line());
                                net_stop.store(true, Ordering::Relaxed);
                                break;
                            }
                            if let Ok(mut s) = net_status.lock() {
                                *s = format!("{} · {backoff_secs}秒后重连", diag.format_for_title());
                            }
                            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                            backoff_secs = (backoff_secs * 2).min(10);
                            continue;
                        }
                    };

                    let quic_connect_ms = connect_t0.elapsed().as_millis() as u64;
                    let initial_path = inspect_active_path(&conn);
                    info!(
                        path = %initial_path,
                        quic_connect_ms,
                        "connected to remote meshdesk peer"
                    );

                    let (mut ctrl_send, mut ctrl_recv) = match conn.open_bi().await {
                        Ok(streams) => streams,
                        Err(err) => {
                            let diag = classify_error(ConnectStage::ControlStream, &format!("{err:#}"));
                            warn!(%err, kind = ?diag.kind, "failed to open control stream");
                            if let Ok(mut s) = net_status.lock() {
                                *s = format!("{} · {backoff_secs}秒后重连", diag.format_for_title());
                            }
                            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                            backoff_secs = (backoff_secs * 2).min(10);
                            continue;
                        }
                    };

                    let auth_t0 = Instant::now();
                    if let Err(err) = write_frame(
                        &mut ctrl_send,
                        &ControlMessage::StartStream {
                            max_width: net_cfg.max_width,
                            fps: net_cfg.fps,
                            bitrate_kbps: net_cfg.bitrate_kbps,
                            monitor_index: net_cfg.monitor,
                            access_token: net_cfg.access_token.clone(),
                            color_bt709_full: true,
                        },
                    )
                    .await
                    {
                        let diag = classify_error(ConnectStage::ControlStream, &format!("{err:#}"));
                        warn!(%err, kind = ?diag.kind, "failed to send StartStream");
                        if let Ok(mut s) = net_status.lock() {
                            *s = format!("{} · {backoff_secs}秒后重连", diag.format_for_title());
                        }
                        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                        backoff_secs = (backoff_secs * 2).min(10);
                        continue;
                    }
                    let stage_timings = Arc::new(Mutex::new(StageTimings {
                        relay_online_ms,
                        quic_connect_ms: Some(quic_connect_ms),
                        auth_stream_info_ms: None,
                        first_frame_ms: None,
                    }));

                    net_dec_reset.store(true, Ordering::Relaxed);
                    net_host_locked.store(false, Ordering::Relaxed);
                    net_manual_reconnect.store(false, Ordering::Relaxed);
                    net_input_proto_ver.store(0, Ordering::Relaxed);
                    net_display_proto_ver.store(0, Ordering::Relaxed);
                    net_auto_muted.store(false, Ordering::Relaxed);
                    net_effective_muted.store(
                        net_manual_muted.load(Ordering::Relaxed),
                        Ordering::Relaxed,
                    );
                    let session_ended = Arc::new(AtomicBool::new(false));
                    let auth_failed = Arc::new(AtomicBool::new(false));
                    let auth_error: Arc<Mutex<Option<DiagnosedError>>> = Arc::new(Mutex::new(None));
                    let monitor_label = Arc::new(Mutex::new(format!("屏#{}", net_cfg.monitor)));

                    let recv_ended = Arc::clone(&session_ended);
                    let recv_auth_failed = Arc::clone(&auth_failed);
                    let recv_auth_error = Arc::clone(&auth_error);
                    let recv_timings = Arc::clone(&stage_timings);
                    let recv_status = Arc::clone(&net_status);
                    let recv_host_os = Arc::clone(&net_host_os);
                    let recv_input_proto_ver = Arc::clone(&net_input_proto_ver);
                    let recv_display_proto_ver = Arc::clone(&net_display_proto_ver);
                    let recv_capture_size = Arc::clone(&net_capture_size);
                    let recv_available_modes = Arc::clone(&net_available_modes);
                    let recv_host_locked = Arc::clone(&net_host_locked);
                    let recv_notice = Arc::clone(&net_notice);
                    let recv_clip = Arc::clone(&net_clip);
                    let recv_mon = Arc::clone(&monitor_label);
                    let clip_enabled = net_cfg.enable_clipboard;
                    let ctrl_recv_task = tokio::spawn(async move {
                        while let Ok(Some(msg)) =
                            read_frame::<_, ControlMessage>(&mut ctrl_recv).await
                        {
                            match msg {
                                ControlMessage::AuthFailed { reason } => {
                                    let diag = classify_error(ConnectStage::Authenticate, &reason);
                                    warn!(%reason, kind = ?diag.kind, "remote host rejected session");
                                    if let Ok(mut s) = recv_status.lock() {
                                        *s = diag.format_for_title();
                                    }
                                    if let Ok(mut slot) = recv_auth_error.lock() {
                                        *slot = Some(diag);
                                    }
                                    recv_auth_failed.store(true, Ordering::Relaxed);
                                    break;
                                }
                                ControlMessage::StreamInfo {
                                    width,
                                    height,
                                    fps,
                                    codec,
                                    screen_width,
                                    screen_height,
                                    capture_width,
                                    capture_height,
                                    monitor_index,
                                    monitor_count,
                                    host_os,
                                    input_protocol_version,
                                    display_protocol_version,
                                    available_modes,
                                } => {
                                    if let Ok(mut t) = recv_timings.lock()
                                        && t.auth_stream_info_ms.is_none()
                                    {
                                        t.auth_stream_info_ms = Some(auth_t0.elapsed().as_millis() as u64);
                                    }
                                    if host_os != PlatformOs::Unknown
                                        && let Ok(mut os_slot) = recv_host_os.lock()
                                    {
                                        *os_slot = host_os;
                                    }
                                    recv_input_proto_ver
                                        .store(input_protocol_version, Ordering::Relaxed);
                                    recv_display_proto_ver
                                        .store(display_protocol_version, Ordering::Relaxed);
                                    let (cap_w, cap_h) = if capture_width > 0 && capture_height > 0 {
                                        (capture_width, capture_height)
                                    } else {
                                        (screen_width, screen_height)
                                    };
                                    if cap_w > 0 && cap_h > 0
                                        && let Ok(mut scr) = recv_capture_size.lock()
                                    {
                                        *scr = (cap_w, cap_h);
                                    }
                                    if !available_modes.is_empty()
                                        && let Ok(mut modes_slot) = recv_available_modes.lock()
                                    {
                                        *modes_slot = available_modes;
                                    }
                                    info!(
                                        width,
                                        height,
                                        screen_width,
                                        screen_height,
                                        capture_width = cap_w,
                                        capture_height = cap_h,
                                        fps,
                                        %codec,
                                        monitor_index,
                                        monitor_count,
                                        ?host_os,
                                        input_protocol_version,
                                        display_protocol_version,
                                        "stream info updated"
                                    );
                                    if let Ok(mut m) = recv_mon.lock() {
                                        *m = format!("屏#{}/{}", monitor_index, monitor_count.max(1));
                                    }
                                }
                                ControlMessage::ClipboardText { text } => {
                                    if clip_enabled
                                        && let Err(err) = recv_clip.apply_remote_text(text)
                                    {
                                        debug!(%err, "failed to apply host clipboard");
                                    }
                                }
                                ControlMessage::HostStatus { state, message } => {
                                    let locked = state != HostDesktopState::Active;
                                    recv_host_locked.store(locked, Ordering::Relaxed);
                                    info!(?state, %message, "remote host desktop state changed");
                                    if !message.is_empty()
                                        && let Ok(mut n) = recv_notice.lock()
                                    {
                                        *n = Some((message, Instant::now()));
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
                    let rx_timings = Arc::clone(&stage_timings);
                    let last_rx_frame_ms = Arc::new(AtomicU64::new(0));
                    let rx_frame_ms = Arc::clone(&last_rx_frame_ms);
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
                            let timings_ref = Arc::clone(&rx_timings);
                            let frame_ms_ref = Arc::clone(&rx_frame_ms);
                            let path_conn = rx_conn.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                match tokio::time::timeout(
                                    VIDEO_READ_TIMEOUT,
                                    read_video_frame(&mut uni),
                                )
                                .await
                                {
                                    Ok(Ok((header, payload))) => {
                                        frame_ms_ref.store(
                                            app_epoch.elapsed().as_millis() as u64 + 1,
                                            Ordering::Relaxed,
                                        );
                                        let prev =
                                            latest_ref.fetch_max(header.frame_id, Ordering::Relaxed);
                                        if prev == 0
                                            && let Ok(mut t) = timings_ref.lock()
                                            && t.first_frame_ms.is_none()
                                        {
                                            t.first_frame_ms = Some(auth_t0.elapsed().as_millis() as u64);
                                            let path_snap = inspect_active_path(&path_conn);
                                            info!(
                                                timings = %t.format_summary(&path_snap.kind.to_string()),
                                                "first remote video frame arrived"
                                            );
                                        }
                                        if header.frame_id > prev {
                                            slot_ref.push(RawEncodedVideo { header, payload });
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        debug!(%err, "failed to read incoming video frame");
                                    }
                                    Err(_) => {
                                        let _ = uni.stop(1u32.into());
                                        debug!("timed out reading incoming video uni-stream (1.5s); stopped stream");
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

                            // 顺序读取每个 20ms 小音频包（~500B），消除并发 spawn 逆序写入 AudioRingBuffer 的竞态
                            let mut latest_seq = 0u64;
                            while !a_stop.load(Ordering::Relaxed) && !a_ended.load(Ordering::Relaxed) {
                                let Ok(mut uni) = audio_conn.accept_uni().await else {
                                    break;
                                };
                                if let Ok((hdr, payload)) = read_audio_frame(&mut uni).await
                                    && hdr.seq > latest_seq
                                    && hdr.codec == AUDIO_CODEC_ADPCM_IMA
                                {
                                    latest_seq = hdr.seq;
                                    let pcm = decode_ima_adpcm_mono(&payload);
                                    a_ring.push_mono(&pcm, hdr.sample_rate);
                                }
                            }
                            audio_conn.close(0u32.into(), b"audio ended");
                        })
                    });

                    let mut last_kind = initial_path.kind;
                    let mut feedback_tick = tokio::time::interval(Duration::from_secs(1));
                    let mut watchdog_tick = tokio::time::interval(WATCHDOG_TICK_INTERVAL);
                    watchdog_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    let mut watchdog = VideoWatchdog::new(Instant::now());
                    let mut seen_rx_frame_ms = 0u64;
                    let mut seen_input_ms = net_last_input_ms.load(Ordering::Relaxed);
                    let mut audio_auto_mute = AudioAutoMuteGuard::new();

                    while !net_stop.load(Ordering::Relaxed)
                        && !session_ended.load(Ordering::Relaxed)
                    {
                        tokio::select! {
                            biased;
                            maybe_prio = prio_rx.recv() => {
                                let Some(msg) = maybe_prio else {
                                    net_stop.store(true, Ordering::Relaxed);
                                    break;
                                };
                                match tokio::time::timeout(
                                    CTRL_WRITE_TIMEOUT,
                                    write_frame(&mut ctrl_send, &msg),
                                )
                                .await
                                {
                                    Ok(Ok(())) => {}
                                    Ok(Err(err)) => {
                                        warn!(%err, "priority control stream write failed");
                                        break;
                                    }
                                    Err(_) => {
                                        warn!("priority control stream write timed out");
                                        break;
                                    }
                                }
                            }
                            _ = watchdog_tick.tick() => {
                                if net_manual_reconnect.swap(false, Ordering::Relaxed) {
                                    warn!("manual wake/reconnect requested by user");
                                    if let Ok(mut s) = net_status.lock() {
                                        *s = "正在手动重连唤醒...".to_string();
                                    }
                                    break;
                                }
                                let now = Instant::now();
                                let cur_rx = last_rx_frame_ms.load(Ordering::Relaxed);
                                if cur_rx != seen_rx_frame_ms {
                                    seen_rx_frame_ms = cur_rx;
                                    watchdog.on_frame_received(now);
                                }
                                let cur_in = net_last_input_ms.load(Ordering::Relaxed);
                                if cur_in != seen_input_ms {
                                    seen_input_ms = cur_in;
                                    watchdog.on_user_input(now);
                                }
                                match watchdog.tick(
                                    now,
                                    net_awaiting_idr.load(Ordering::Relaxed),
                                    net_host_locked.load(Ordering::Relaxed),
                                ) {
                                    WatchdogAction::Healthy => {}
                                    WatchdogAction::RequestKeyframe { attempt } => {
                                        debug!(attempt, "video watchdog requesting IDR keyframe");
                                        if tokio::time::timeout(
                                            CTRL_WRITE_TIMEOUT,
                                            write_frame(&mut ctrl_send, &ControlMessage::RequestKeyframe),
                                        )
                                        .await
                                        .is_err()
                                        {
                                            warn!("failed to send watchdog keyframe request");
                                            break;
                                        }
                                    }
                                    WatchdogAction::ForceReconnect { reason } => {
                                        warn!(reason, "video watchdog forcing session reconnect");
                                        if let Ok(mut s) = net_status.lock() {
                                            *s = reason.to_string();
                                        }
                                        if let Ok(mut n) = net_notice.lock() {
                                            *n = Some((reason.to_string(), Instant::now()));
                                        }
                                        break;
                                    }
                                }
                            }
                            maybe_msg = ctrl_rx.recv() => {
                                let Some(msg) = maybe_msg else {
                                    net_stop.store(true, Ordering::Relaxed);
                                    break;
                                };
                                match tokio::time::timeout(
                                    CTRL_WRITE_TIMEOUT,
                                    write_frame(&mut ctrl_send, &msg),
                                )
                                .await
                                {
                                    Ok(Ok(())) => {}
                                    Ok(Err(err)) => {
                                        warn!(%err, "control stream write failed");
                                        break;
                                    }
                                    Err(_) => {
                                        warn!("control stream write timed out");
                                        break;
                                    }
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
                                net_video_rtt_ms.store(
                                    rtt_ms.round().clamp(0.0, 60_000.0) as u32,
                                    Ordering::Relaxed,
                                );
                                let mon = monitor_label
                                    .lock()
                                    .map(|m| m.clone())
                                    .unwrap_or_default();
                                let kind_zh = match snap.kind {
                                    ActivePathKind::Direct => "P2P直连",
                                    ActivePathKind::Relay => "中继",
                                    ActivePathKind::Unknown => "探测中",
                                };
                                if let Ok(mut s) = net_status.lock() {
                                    *s = format!("{kind_zh} {rtt_ms:.0}ms · {mon}");
                                }
                                let net_drops = net_encoded.dropped_count();
                                if net_cfg.enable_audio {
                                    match audio_auto_mute.on_tick(rtt_ms, net_drops) {
                                        AudioAutoMuteAction::AutoMuted => {
                                            net_auto_muted.store(true, Ordering::Relaxed);
                                            net_effective_muted.store(true, Ordering::Relaxed);
                                            if let Some(ring) = &net_audio_ring {
                                                ring.clear();
                                            }
                                            warn!(rtt_ms, "high latency/loss detected; auto-pausing remote audio");
                                            if let Ok(mut n) = net_notice.lock() {
                                                *n = Some(("高延迟已自动暂停音频".to_string(), Instant::now()));
                                            }
                                        }
                                        AudioAutoMuteAction::AutoResumed => {
                                            net_auto_muted.store(false, Ordering::Relaxed);
                                            let manual = net_manual_muted.load(Ordering::Relaxed);
                                            net_effective_muted.store(manual, Ordering::Relaxed);
                                            info!(rtt_ms, "latency recovered; auto-resuming remote audio");
                                            if !manual
                                                && let Ok(mut n) = net_notice.lock()
                                            {
                                                *n = Some(("延迟恢复，音频已恢复".to_string(), Instant::now()));
                                            }
                                        }
                                        AudioAutoMuteAction::Unchanged => {}
                                    }
                                }
                                // 仅上报编码/解码链路丢帧，不把本地 UI 刷新丢帧混入网络拥塞信号
                                let fb = ControlMessage::StreamFeedback {
                                    rtt_ms,
                                    decoded_fps: net_fps.load(Ordering::Relaxed).min(255) as u8,
                                    dropped_frames: net_drops,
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
                        let diag = auth_error
                            .lock()
                            .ok()
                            .and_then(|mut g| g.take())
                            .unwrap_or_else(|| {
                                classify_error(
                                    ConnectStage::Authenticate,
                                    "authentication failed",
                                )
                            });
                        eprintln!("{}", diag.to_stderr_line());
                        tokio::time::sleep(Duration::from_millis(2500)).await;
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

                drop_upload_task.abort();
                if let Some(router) = host_router {
                    let _ = router.shutdown().await;
                }
                endpoint.close().await;
            });
        })
        .context("failed to spawn network runtime thread")?;

    let init_width = if cfg.max_width == 0 {
        1280
    } else {
        (cfg.max_width as usize).clamp(640, 1920)
    };
    let init_height = (init_width * 9 / 16).max(360);
    let poll_interval = Duration::from_millis((500 / (cfg.fps as u64).clamp(15, 60)).clamp(4, 16));

    let event_loop = EventLoop::new().context("failed to create native viewer event loop")?;
    let mut app = ViewerApp {
        viewport: None,
        init_error: None,
        framebuffer: vec![0x0018_1A1Fu32; init_width * init_height],
        frame_width: init_width,
        frame_height: init_height,
        needs_redraw: true,
        poll_interval,
        display_slot,
        recycle_slot,
        encoded_slot,
        stop_flag: Arc::clone(&stop_flag),
        manual_muted_flag,
        auto_muted_flag,
        effective_muted_flag,
        audio_ring,
        host_desktop_locked,
        manual_reconnect_flag,
        status_text,
        remote_host_os,
        remote_input_proto_ver,
        remote_display_proto_ver,
        remote_capture_size,
        remote_available_modes,
        shared_notice,
        live_fps,
        app_epoch,
        last_user_input_ms,
        prio_tx,
        ctrl_tx,
        drop_tx,
        dual_mode,
        enable_audio: cfg.enable_audio,
        max_screenshots_mb: cfg.max_screenshots_mb,
        initial_max_width: cfg.max_width,
        client_os: PlatformOs::current(),
        last_host_os: PlatformOs::Unknown,
        keymap_mode: KeymapMode::Smart,
        view_scale_mode: ViewScaleMode::Adaptive,
        scale_filter: ScaleFilter::from_config_str(&cfg.scale_filter),
        auto_aspect_snap: cfg.auto_aspect_snap,
        match_host_display_mode: cfg.match_host_display_mode,
        preferred_remote_resolution: cfg
            .preferred_remote_resolution
            .as_deref()
            .and_then(parse_resolution_preset),
        selected_mode_index: None,
        initial_fit_applied: false,
        last_resize_at: None,
        last_snapped_logical: None,
        pending_viewport_sync_at: None,
        last_sent_encode_width: cfg.max_width,
        last_sent_host_mode_logical: None,
        view_only: cfg.view_only,
        is_focused: true,
        hotkey_mod_down: false,
        last_cursor_pos: None,
        input_state: ClientInputState::default(),
        last_hotkey_time: Instant::now() - Duration::from_secs(1),
        last_wake_hotkey: None,
        flash_notice: None,
        fps_frames: 0,
        fps_timer: Instant::now(),
    };

    let run_res = event_loop.run_app(&mut app);
    stop_flag.store(true, Ordering::Relaxed);
    if let Some(err) = app.init_error {
        bail!("{err}");
    }
    run_res.context("native viewer event loop failed")?;
    Ok(())
}

/// 独立 QUIC 文件传输模式（`--send-file` / `--pull-file` / `--list-remote-files`）。
pub async fn run_file_transfer_mode(job: FileTransferJob) -> Result<()> {
    let transport_cfg = TransportConfig {
        key_path: Some(job.key_path.clone()),
        relay_url: job.relay_url.clone(),
        enable_n0_discovery: job.enable_n0_discovery,
        alpns: vec![],
    };

    let endpoint = bind_endpoint(&transport_cfg).await?;
    endpoint.online().await;

    let addr = resolve_target_addr(
        job.ticket.as_deref(),
        job.peer_id.as_deref(),
        job.relay_url.as_ref(),
    )?;
    let target = PeerTarget {
        addr,
        access_token: job.access_token.clone(),
        timeout: None,
    };
    let client = IrohRemoteClient::new(endpoint.clone());

    let outcome: Result<()> = async {
        match job.action {
            FileTransferAction::List => {
                let listing = client.list_files(&target).await?;
                println!("Connected file channel | path={}", listing.path);
                println!("Remote shared directory: {}", listing.dir);
                if listing.files.is_empty() {
                    println!("  (empty)");
                } else {
                    for f in listing.files {
                        println!("  {:>12}  {}", format_bytes(f.size), f.name);
                    }
                }
            }
            FileTransferAction::Push {
                local_path,
                remote_name,
            } => {
                let label = remote_name
                    .clone()
                    .or_else(|| {
                        local_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(String::from)
                    })
                    .unwrap_or_else(|| local_path.display().to_string());
                let progress_cb = Arc::new(move |p: TransferProgress| {
                    let pct = if p.total_bytes > 0 {
                        (p.transferred_bytes as f64 / p.total_bytes as f64) * 100.0
                    } else {
                        100.0
                    };
                    let mbps = (p.transferred_bytes as f64 / (1024.0 * 1024.0))
                        / p.elapsed.as_secs_f64().max(0.001);
                    eprint!(
                        "\rUploading {} : {}/{} ({:.1}%) @ {:.2} MiB/s",
                        label,
                        format_bytes(p.transferred_bytes),
                        format_bytes(p.total_bytes),
                        pct,
                        mbps
                    );
                    let _ = std::io::stderr().flush();
                });

                if local_path.is_dir() {
                    let batch = client
                        .push_path(&target, &local_path, remote_name.as_deref(), Some(progress_cb))
                        .await?;
                    let elapsed = batch.elapsed.as_secs_f64().max(0.001);
                    let mbps = (batch.total_bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                    eprintln!();
                    println!(
                        "Directory upload complete: {} file(s), {} in {:.2}s ({:.2} MiB/s)",
                        batch.files_transferred,
                        format_bytes(batch.total_bytes),
                        elapsed,
                        mbps
                    );
                } else {
                    let receipt = client
                        .push_file(
                            &target,
                            &local_path,
                            remote_name.as_deref(),
                            Some(progress_cb),
                        )
                        .await?;
                    let elapsed = receipt.elapsed.as_secs_f64().max(0.001);
                    let mbps = (receipt.bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                    eprintln!();
                    println!("Connected file channel | path={}", receipt.path);
                    let resume_note = if receipt.resumed_bytes > 0 {
                        format!(", resumed={}", format_bytes(receipt.resumed_bytes))
                    } else {
                        String::new()
                    };
                    println!(
                        "Upload complete: {} ({}{}) in {:.2}s ({:.2} MiB/s, crc32={:08x})",
                        receipt.filename,
                        format_bytes(receipt.bytes),
                        resume_note,
                        elapsed,
                        mbps,
                        receipt.crc32
                    );
                }
            }
            FileTransferAction::Pull { remote_name, out } => {
                let dest = match out {
                    Some(path) => PullDestination::ExactPath(path),
                    None => PullDestination::IntoDir(PathBuf::from(".")),
                };
                let label = remote_name.clone();
                let progress_cb = Arc::new(move |p: TransferProgress| {
                    let pct = if p.total_bytes > 0 {
                        (p.transferred_bytes as f64 / p.total_bytes as f64) * 100.0
                    } else {
                        100.0
                    };
                    let mbps = (p.transferred_bytes as f64 / (1024.0 * 1024.0))
                        / p.elapsed.as_secs_f64().max(0.001);
                    eprint!(
                        "\rDownloading {} : {}/{} ({:.1}%) @ {:.2} MiB/s",
                        label,
                        format_bytes(p.transferred_bytes),
                        format_bytes(p.total_bytes),
                        pct,
                        mbps
                    );
                    let _ = std::io::stderr().flush();
                });

                let receipt = client
                    .pull_file(&target, &remote_name, dest, Some(progress_cb))
                    .await?;
                let elapsed = receipt.elapsed.as_secs_f64().max(0.001);
                let mbps = (receipt.bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                let saved_display = receipt
                    .saved_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or(receipt.filename);
                eprintln!();
                println!("Connected file channel | path={}", receipt.path);
                println!(
                    "Download complete: {} ({}) in {:.2}s ({:.2} MiB/s, crc32={:08x})",
                    saved_display,
                    format_bytes(receipt.bytes),
                    elapsed,
                    mbps,
                    receipt.crc32
                );
            }
        }
        Ok(())
    }
    .await;

    endpoint.close().await;
    outcome
}

/// 网络连通性与打洞诊断模式（`--ping-only` / `--interactive`）。
pub async fn run_diagnostic_mode(job: DiagnosticJob) -> Result<()> {
    let transport_cfg = TransportConfig {
        key_path: Some(job.key_path.clone()),
        relay_url: job.relay_url.clone(),
        enable_n0_discovery: job.enable_n0_discovery,
        alpns: vec![],
    };

    let endpoint = bind_endpoint(&transport_cfg).await?;
    endpoint.online().await;

    let my_id = endpoint.id();
    info!(%my_id, "meshdesk online (diagnostic mode)");

    let addr = resolve_target_addr(
        job.ticket.as_deref(),
        job.peer_id.as_deref(),
        job.relay_url.as_ref(),
    )?;
    let target = PeerTarget {
        addr,
        access_token: job.access_token.clone(),
        timeout: None,
    };
    let client = IrohRemoteClient::new(endpoint.clone());

    let connect_start = Instant::now();
    let mut session = client.open_probe(&target).await?;
    let initial_path = session.initial_path();
    println!(
        "Connected in {:.1}ms | local={}/{} | local_id={my_id} | path={initial_path}",
        connect_start.elapsed().as_secs_f64() * 1000.0,
        std::env::consts::OS,
        std::env::consts::ARCH,
    );

    let mut last_kind = initial_path.kind;

    let outcome: Result<()> = async {
        match job.mode {
            DiagnosticMode::Interactive => {
                println!("Interactive echo mode. Type a line and press Enter (Ctrl+D to quit):");
                let stdin = BufReader::new(tokio::io::stdin());
                let mut lines = stdin.lines();

                while let Some(line) = lines.next_line().await? {
                    let sample = session.ping(&line).await?;
                    let rtt_ms = sample.rtt.as_secs_f64() * 1000.0;
                    if sample.path.kind != last_kind {
                        println!(
                            ">>> PATH SWITCHED: {last_kind} -> {} ({})",
                            sample.path.kind, sample.path
                        );
                        last_kind = sample.path.kind;
                    }
                    println!(
                        "[#{}] echo={:?} | app_rtt={rtt_ms:.2}ms | client_path={} | {}",
                        sample.seq, sample.payload, sample.path, sample.host_note
                    );
                }
            }
            DiagnosticMode::Ping { count, interval_ms } => {
                let interval = Duration::from_millis(interval_ms);
                let mut seq = 1u64;

                loop {
                    let sample = session.ping(&format!("ping-{seq}")).await?;
                    let rtt_ms = sample.rtt.as_secs_f64() * 1000.0;
                    if sample.path.kind != last_kind {
                        if sample.path.kind == ActivePathKind::Direct {
                            println!(
                                ">>> HOLE PUNCH UPGRADE: {last_kind} -> DIRECT ({})",
                                sample.path
                            );
                        } else {
                            println!(
                                ">>> PATH SWITCHED: {last_kind} -> {} ({})",
                                sample.path.kind, sample.path
                            );
                        }
                        last_kind = sample.path.kind;
                    }
                    println!(
                        "[#{}] app_rtt={rtt_ms:.2}ms | client_path={} | {}",
                        sample.seq, sample.path, sample.host_note
                    );

                    if count > 0 && seq >= count {
                        break;
                    }
                    seq += 1;
                    tokio::time::sleep(interval).await;
                }
            }
        }
        Ok(())
    }
    .await;

    session.close().await;
    endpoint.close().await;
    outcome
}

/// 持有原生 `winit` 窗口与 `softbuffer` 像素渲染表面（字段声明顺序保证 `surface` 先于 `window` 释放）。
struct ViewportSurface {
    surface: SoftbufferSurface<Arc<Window>, Arc<Window>>,
    _context: SoftbufferContext<Arc<Window>>,
    window: Arc<Window>,
    surface_size: (u32, u32),
}

struct ViewerApp {
    viewport: Option<ViewportSurface>,
    init_error: Option<String>,
    framebuffer: Vec<u32>,
    frame_width: usize,
    frame_height: usize,
    needs_redraw: bool,
    poll_interval: Duration,
    display_slot: Arc<FreshnessSlot<DecodedDisplayFrame>>,
    recycle_slot: Arc<FreshnessSlot<Vec<u32>>>,
    encoded_slot: Arc<FreshnessSlot<RawEncodedVideo>>,
    stop_flag: Arc<AtomicBool>,
    manual_muted_flag: Arc<AtomicBool>,
    auto_muted_flag: Arc<AtomicBool>,
    effective_muted_flag: Arc<AtomicBool>,
    audio_ring: Option<Arc<AudioRingBuffer>>,
    host_desktop_locked: Arc<AtomicBool>,
    manual_reconnect_flag: Arc<AtomicBool>,
    status_text: Arc<Mutex<String>>,
    remote_host_os: Arc<Mutex<PlatformOs>>,
    remote_input_proto_ver: Arc<AtomicU8>,
    remote_display_proto_ver: Arc<AtomicU8>,
    remote_capture_size: Arc<Mutex<(u16, u16)>>,
    remote_available_modes: Arc<Mutex<Vec<RemoteDisplayModeInfo>>>,
    shared_notice: Arc<Mutex<Option<(String, Instant)>>>,
    live_fps: Arc<AtomicU32>,
    app_epoch: Instant,
    last_user_input_ms: Arc<AtomicU64>,
    prio_tx: mpsc::Sender<ControlMessage>,
    ctrl_tx: mpsc::Sender<ControlMessage>,
    drop_tx: mpsc::Sender<PathBuf>,
    dual_mode: bool,
    enable_audio: bool,
    max_screenshots_mb: u64,
    initial_max_width: u16,
    client_os: PlatformOs,
    last_host_os: PlatformOs,
    keymap_mode: KeymapMode,
    view_scale_mode: ViewScaleMode,
    scale_filter: ScaleFilter,
    auto_aspect_snap: bool,
    match_host_display_mode: bool,
    preferred_remote_resolution: Option<(u16, u16)>,
    selected_mode_index: Option<usize>,
    initial_fit_applied: bool,
    last_resize_at: Option<Instant>,
    last_snapped_logical: Option<(u32, u32)>,
    pending_viewport_sync_at: Option<Instant>,
    last_sent_encode_width: u16,
    last_sent_host_mode_logical: Option<(u16, u16)>,
    view_only: bool,
    is_focused: bool,
    hotkey_mod_down: bool,
    last_cursor_pos: Option<PhysicalPosition<f64>>,
    input_state: ClientInputState,
    last_hotkey_time: Instant,
    last_wake_hotkey: Option<Instant>,
    flash_notice: Option<(String, Instant)>,
    fps_frames: u32,
    fps_timer: Instant,
}

impl ViewerApp {
    fn supports_scancode_v2(&self) -> bool {
        self.remote_input_proto_ver.load(Ordering::Relaxed) >= INPUT_PROTOCOL_V2_SCANCODE
    }

    fn supports_display_v1(&self) -> bool {
        self.remote_display_proto_ver.load(Ordering::Relaxed) >= DISPLAY_PROTOCOL_V1_VIEWPORT
    }

    fn supports_display_v2(&self) -> bool {
        self.remote_display_proto_ver.load(Ordering::Relaxed) >= DISPLAY_PROTOCOL_V2_HOST_MODE
    }

    fn current_monitor_logical_size(&self) -> Option<(u32, u32)> {
        let vp = self.viewport.as_ref()?;
        let mon = vp.window.current_monitor()?;
        let scale = mon.scale_factor().max(0.5);
        let logical = mon.size().to_logical::<f64>(scale);
        let w = logical.width.round() as u32;
        let h = logical.height.round() as u32;
        if w > 0 && h > 0 {
            Some((w, h))
        } else {
            None
        }
    }

    fn request_aspect_snap(&mut self, initial_fit: bool) {
        if !self.auto_aspect_snap || self.view_scale_mode != ViewScaleMode::Adaptive {
            return;
        }
        let Some(vp) = &self.viewport else {
            return;
        };
        if vp.window.is_maximized() || vp.window.fullscreen().is_some() {
            return;
        }
        let scale = vp.window.scale_factor().max(0.5);
        let cur_phys = vp.window.inner_size();
        if cur_phys.width == 0 || cur_phys.height == 0 {
            return;
        }
        let cur_log = cur_phys.to_logical::<f64>(scale);
        let cur_pair = (cur_log.width.round() as u32, cur_log.height.round() as u32);
        let mon_log = self.current_monitor_logical_size();
        let target = if initial_fit {
            compute_initial_fitted_logical_size(
                (self.frame_width, self.frame_height),
                mon_log,
                self.initial_max_width as u32,
            )
        } else {
            let work_area = mon_log.map(|(mw, mh)| {
                (
                    ((mw as f64) * 0.94).round() as u32,
                    ((mh as f64) * 0.88).round() as u32,
                )
            });
            compute_snapped_logical_size(
                cur_pair,
                (self.frame_width, self.frame_height),
                work_area,
                (320, 200),
                0.015,
            )
        };
        if let Some((tw, th)) = target
            && (tw.abs_diff(cur_pair.0) > 2 || th.abs_diff(cur_pair.1) > 2)
        {
            self.last_snapped_logical = Some((tw, th));
            let _ = vp.window.request_inner_size(LogicalSize::new(tw, th));
            self.pending_viewport_sync_at = Some(Instant::now());
        }
    }

    fn maybe_sync_dynamic_viewport(&mut self, force_host_mode: bool) {
        if !self.supports_display_v1() {
            return;
        }
        let Some(vp) = &self.viewport else {
            return;
        };
        let phys = vp.window.inner_size();
        if phys.width == 0 || phys.height == 0 {
            return;
        }
        let scale = vp.window.scale_factor().max(0.5);
        let logical = phys.to_logical::<f64>(scale);
        let lw = logical.width.round().clamp(1.0, u16::MAX as f64) as u16;
        let lh = logical.height.round().clamp(1.0, u16::MAX as f64) as u16;
        let (sw, sh) = self
            .remote_capture_size
            .lock()
            .map(|s| *s)
            .unwrap_or((0, 0));
        let remote_screen = if sw > 0 && sh > 0 {
            (sw as usize, sh as usize)
        } else {
            (self.frame_width, self.frame_height)
        };
        let target_w = compute_dynamic_encode_width(
            (phys.width as usize, phys.height as usize),
            remote_screen,
            self.initial_max_width as usize,
        );
        let native_aligned_w = (remote_screen.0 & !7).clamp(640, 3840) as u16;
        let want_host_mode = self.match_host_display_mode && self.supports_display_v2();
        let encode_changed = target_w >= 640
            && (target_w.abs_diff(self.last_sent_encode_width) >= 64
                || (target_w == native_aligned_w && target_w != self.last_sent_encode_width));
        let host_mode_changed = want_host_mode
            && (force_host_mode
                || self.last_sent_host_mode_logical.is_none_or(|(pw, ph)| {
                    pw.abs_diff(lw) > 16 || ph.abs_diff(lh) > 16
                }));
        if encode_changed || host_mode_changed {
            let scale_x100 = (scale * 100.0).round().clamp(50.0, 500.0) as u16;
            let msg = ControlMessage::SetViewport {
                logical_width: lw,
                logical_height: lh,
                scale_factor_x100: scale_x100,
                encode_max_width: target_w,
                request_host_mode_match: want_host_mode,
            };
            if self.prio_tx.try_send(msg).is_ok() {
                if target_w >= 640 {
                    self.last_sent_encode_width = target_w;
                }
                if want_host_mode {
                    self.last_sent_host_mode_logical = Some((lw, lh));
                }
                info!(
                    target_encode_width = target_w,
                    logical_w = lw,
                    logical_h = lh,
                    scale,
                    want_host_mode,
                    "sent dynamic viewport sync"
                );
            }
        }
    }

    fn release_all_inputs(&mut self) {
        let supports_v2 = self.supports_scancode_v2();
        self.input_state.release_all(&self.prio_tx, supports_v2);
    }

    fn current_host_os(&mut self) -> PlatformOs {
        let host_os = self
            .remote_host_os
            .lock()
            .map(|os| *os)
            .unwrap_or(PlatformOs::Unknown);
        if host_os != self.last_host_os {
            self.release_all_inputs();
            self.last_host_os = host_os;
        }
        host_os
    }

    fn current_mapper(&mut self) -> CrossPlatformKeyMapper {
        let host_os = self.current_host_os();
        CrossPlatformKeyMapper::new(self.client_os, host_os, self.keymap_mode)
    }

    fn mark_user_input(&self) {
        self.last_user_input_ms.store(
            self.app_epoch.elapsed().as_millis() as u64 + 1,
            Ordering::Relaxed,
        );
    }

    fn current_view_size(&self) -> Option<(usize, usize)> {
        let size = self.viewport.as_ref()?.window.inner_size();
        if size.width == 0 || size.height == 0 {
            None
        } else {
            Some((size.width as usize, size.height as usize))
        }
    }

    fn cursor_in_viewport(&self) -> bool {
        let Some(pos) = self.last_cursor_pos else {
            return false;
        };
        let Some(view_size) = self.current_view_size() else {
            return false;
        };
        map_viewport_cursor_to_normalized_with_mode(
            pos.x as f32,
            pos.y as f32,
            view_size,
            (self.frame_width, self.frame_height),
            self.view_scale_mode,
            false,
        )
        .is_some()
    }

    fn present_frame(&mut self) {
        let Some(vp) = self.viewport.as_mut() else {
            return;
        };
        let inner = vp.window.inner_size();
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        if vp.surface_size != (inner.width, inner.height)
            && let (Some(nw), Some(nh)) = (NonZeroU32::new(inner.width), NonZeroU32::new(inner.height))
        {
            if let Err(err) = vp.surface.resize(nw, nh) {
                warn!(
                    %err,
                    width = inner.width,
                    height = inner.height,
                    "failed to resize softbuffer surface"
                );
                return;
            }
            vp.surface_size = (inner.width, inner.height);
        }
        let mut buf = match vp.surface.buffer_mut() {
            Ok(b) => b,
            Err(err) => {
                debug!(%err, "failed to acquire softbuffer pixel buffer");
                return;
            }
        };
        let _ = blit_xrgb_to_surface_with_filter(
            &self.framebuffer,
            (self.frame_width, self.frame_height),
            &mut buf,
            (inner.width as usize, inner.height as usize),
            self.view_scale_mode,
            self.scale_filter,
        );
        if let Err(err) = buf.present() {
            debug!(%err, "failed to present softbuffer frame");
        }
    }

    fn update_title(&mut self) {
        self.live_fps.store(self.fps_frames, Ordering::Relaxed);
        let current_fps = self.fps_frames;
        self.fps_frames = 0;
        self.fps_timer = Instant::now();

        let mapper = self.current_mapper();
        let host_os = mapper.host_os();
        let net_info = self
            .status_text
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let dropped = self.encoded_slot.dropped_count() + self.display_slot.dropped_count();
        let mut badges = String::new();
        let host_tag = host_os.short_label();
        if !host_tag.is_empty() {
            badges.push_str(&format!(" [{host_tag}]"));
        }
        if mapper.is_cross_macos_pair() {
            badges.push_str(&format!(" [{}]", self.keymap_mode.label_zh()));
        }
        if self.view_scale_mode != ViewScaleMode::Adaptive {
            badges.push_str(&format!(" [{}]", self.view_scale_mode.label_zh()));
        }
        if !self.auto_aspect_snap {
            badges.push_str(" [自由比例]");
        }
        if self.scale_filter != ScaleFilter::Auto {
            badges.push_str(&format!(" [滤镜:{}]", self.scale_filter.label_zh()));
        }
        if self.match_host_display_mode {
            badges.push_str(" [匹配远端分辨率]");
        }
        if self.dual_mode {
            badges.push_str(" [双端互控]");
        }
        if self.view_only {
            badges.push_str(" [仅观看]");
        }
        if self.host_desktop_locked.load(Ordering::Relaxed) {
            badges.push_str(" [已锁屏/安全桌面]");
        }
        if self.manual_muted_flag.load(Ordering::Relaxed) || !self.enable_audio {
            badges.push_str(" [静音]");
        } else if self.auto_muted_flag.load(Ordering::Relaxed) {
            badges.push_str(" [高延迟静音]");
        }
        if let Ok(mut shared) = self.shared_notice.lock()
            && let Some((msg, at)) = shared.take()
        {
            self.flash_notice = Some((msg, at));
        }
        let notice = match &self.flash_notice {
            Some((msg, at)) if at.elapsed() < Duration::from_secs(3) => format!(" · [{msg}]"),
            _ => {
                self.flash_notice = None;
                String::new()
            }
        };
        let drop_tag = if dropped > 0 {
            format!(" · 丢帧:{dropped}")
        } else {
            String::new()
        };
        let (cap_w, cap_h) = self
            .remote_capture_size
            .lock()
            .map(|s| *s)
            .unwrap_or((0, 0));
        let res_label = if cap_w > 0
            && cap_h > 0
            && (cap_w as usize).abs_diff(self.frame_width) > 8
        {
            format!("{}×{} (源{}×{})", self.frame_width, self.frame_height, cap_w, cap_h)
        } else {
            format!("{}×{}", self.frame_width, self.frame_height)
        };
        let hk = hotkey_modifier_label();
        if let Some(vp) = &self.viewport {
            vp.window.set_title(&format!(
                "MeshDesk · {res_label} · {net_info} · {current_fps}fps{drop_tag}{badges}{notice}  |  {hk}: 1-4切屏 Z缩放 A贴合 F滤镜 D分辨率 P切分辨率 S截图 V仅观看 M静音 R关键帧 W唤醒/重连 K键位 Esc退出"
            ));
        }
    }

    fn handle_hotkey(&mut self, code: WinitKeyCode, event_loop: &ActiveEventLoop) {
        if code == WinitKeyCode::Escape {
            self.release_all_inputs();
            self.stop_flag.store(true, Ordering::Relaxed);
            event_loop.exit();
            return;
        }
        if self.last_hotkey_time.elapsed() < Duration::from_millis(250) {
            return;
        }
        match code {
            WinitKeyCode::Digit1 => {
                let _ = self
                    .prio_tx
                    .try_send(ControlMessage::SwitchMonitor { monitor_index: 0 });
                self.input_state.mouse.reset();
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::Digit2 => {
                let _ = self
                    .prio_tx
                    .try_send(ControlMessage::SwitchMonitor { monitor_index: 1 });
                self.input_state.mouse.reset();
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::Digit3 => {
                let _ = self
                    .prio_tx
                    .try_send(ControlMessage::SwitchMonitor { monitor_index: 2 });
                self.input_state.mouse.reset();
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::Digit4 => {
                let _ = self
                    .prio_tx
                    .try_send(ControlMessage::SwitchMonitor { monitor_index: 3 });
                self.input_state.mouse.reset();
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::KeyZ => {
                self.view_scale_mode = self.view_scale_mode.toggle();
                self.input_state.mouse.reset();
                self.needs_redraw = true;
                info!(mode = ?self.view_scale_mode, "toggled viewport scale mode");
                self.flash_notice = Some((
                    format!("缩放: {}", self.view_scale_mode.label_zh()),
                    Instant::now(),
                ));
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::KeyA => {
                self.auto_aspect_snap = !self.auto_aspect_snap;
                if self.auto_aspect_snap {
                    self.request_aspect_snap(false);
                }
                self.flash_notice = Some((
                    if self.auto_aspect_snap {
                        "窗口贴合: 自动"
                    } else {
                        "窗口贴合: 自由比例"
                    }
                    .to_string(),
                    Instant::now(),
                ));
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::KeyF => {
                self.scale_filter = self.scale_filter.toggle();
                self.needs_redraw = true;
                self.flash_notice = Some((
                    format!("滤镜: {}", self.scale_filter.label_zh()),
                    Instant::now(),
                ));
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::KeyD => {
                if !self.supports_display_v2() {
                    self.flash_notice = Some((
                        "被控端版本不支持物理分辨率匹配".to_string(),
                        Instant::now(),
                    ));
                } else if self.match_host_display_mode {
                    self.match_host_display_mode = false;
                    self.last_sent_host_mode_logical = None;
                    let _ = self.prio_tx.try_send(ControlMessage::RestoreHostDisplay);
                    self.flash_notice = Some((
                        "已还原被控端原始分辨率".to_string(),
                        Instant::now(),
                    ));
                } else {
                    self.match_host_display_mode = true;
                    self.last_sent_host_mode_logical = None;
                    self.maybe_sync_dynamic_viewport(true);
                    self.flash_notice = Some((
                        "远端分辨率匹配: 开启（断连自动还原）".to_string(),
                        Instant::now(),
                    ));
                }
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::KeyP => {
                if !self.supports_display_v2() {
                    self.flash_notice = Some((
                        "被控端版本不支持手动切换分辨率".to_string(),
                        Instant::now(),
                    ));
                } else {
                    let modes = self
                        .remote_available_modes
                        .lock()
                        .map(|m| m.clone())
                        .unwrap_or_default();
                    if modes.is_empty() {
                        self.flash_notice = Some((
                            "被控端未上报可用原生分辨率列表".to_string(),
                            Instant::now(),
                        ));
                    } else {
                        let next_idx = match self.selected_mode_index {
                            None => Some(0),
                            Some(i) if i + 1 < modes.len() => Some(i + 1),
                            Some(_) => None,
                        };
                        self.selected_mode_index = next_idx;
                        if let Some(idx) = next_idx {
                            let mode = &modes[idx];
                            let scale_x100 = if mode.hidpi { 200 } else { 100 };
                            let cap = if self.initial_max_width == 0 {
                                3840
                            } else {
                                self.initial_max_width.clamp(640, 3840)
                            };
                            let enc_w = mode.width.clamp(640, cap);
                            let _ = self.prio_tx.try_send(ControlMessage::SetViewport {
                                logical_width: mode.width,
                                logical_height: mode.height,
                                scale_factor_x100: scale_x100,
                                encode_max_width: enc_w,
                                request_host_mode_match: true,
                            });
                            self.match_host_display_mode = true;
                            self.last_sent_host_mode_logical = Some((mode.width, mode.height));
                            let hz_tag = if mode.refresh_hz > 0 {
                                format!(" @{}Hz", mode.refresh_hz)
                            } else {
                                String::new()
                            };
                            let hidpi_tag = if mode.hidpi { " HiDPI" } else { "" };
                            self.flash_notice = Some((
                                format!(
                                    "远端分辨率: {}×{}{hz_tag}{hidpi_tag} ({}/{})",
                                    mode.width,
                                    mode.height,
                                    idx + 1,
                                    modes.len()
                                ),
                                Instant::now(),
                            ));
                        } else {
                            self.match_host_display_mode = false;
                            self.last_sent_host_mode_logical = None;
                            let _ = self.prio_tx.try_send(ControlMessage::RestoreHostDisplay);
                            self.flash_notice = Some((
                                "已还原被控端原始分辨率".to_string(),
                                Instant::now(),
                            ));
                        }
                    }
                }
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::KeyR => {
                let _ = self.prio_tx.try_send(ControlMessage::RequestKeyframe);
                self.flash_notice = Some(("已刷新关键帧".to_string(), Instant::now()));
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::KeyW => {
                let double_tap = self
                    .last_wake_hotkey
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(4));
                if double_tap || self.prio_tx.try_send(ControlMessage::WakeHost).is_err() {
                    self.manual_reconnect_flag.store(true, Ordering::Relaxed);
                    self.last_wake_hotkey = None;
                    self.flash_notice =
                        Some(("正在窗口内强制重连唤醒...".to_string(), Instant::now()));
                } else {
                    self.last_wake_hotkey = Some(Instant::now());
                    self.flash_notice = Some((
                        "已发送唤醒指令（4秒内再按强制重连）".to_string(),
                        Instant::now(),
                    ));
                }
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::KeyK => {
                self.release_all_inputs();
                self.keymap_mode = self.keymap_mode.toggle();
                let host_os = self.current_host_os();
                info!(
                    keymap_mode = ?self.keymap_mode,
                    client_os = ?self.client_os,
                    ?host_os,
                    "toggled keymap mode"
                );
                self.flash_notice = Some((self.keymap_mode.label_zh().to_string(), Instant::now()));
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::KeyV => {
                self.view_only = !self.view_only;
                if self.view_only {
                    self.release_all_inputs();
                }
                info!(view_only = self.view_only, "toggled view-only mode");
                self.flash_notice = Some((
                    if self.view_only {
                        "仅观看"
                    } else {
                        "键鼠控制"
                    }
                    .to_string(),
                    Instant::now(),
                ));
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::KeyS => {
                match save_screenshot_bmp(
                    &self.framebuffer,
                    self.frame_width,
                    self.frame_height,
                    self.max_screenshots_mb,
                ) {
                    Ok(path) => {
                        info!(path = %path.display(), "saved remote screenshot");
                        println!("截图已保存：{}", path.display());
                        self.flash_notice = Some(("截图已保存".to_string(), Instant::now()));
                    }
                    Err(err) => {
                        warn!(%err, "failed to save screenshot");
                    }
                }
                self.last_hotkey_time = Instant::now();
            }
            WinitKeyCode::KeyM => {
                let now_muted = !self.manual_muted_flag.load(Ordering::Relaxed);
                self.manual_muted_flag.store(now_muted, Ordering::Relaxed);
                let effective = now_muted || self.auto_muted_flag.load(Ordering::Relaxed);
                self.effective_muted_flag.store(effective, Ordering::Relaxed);
                if effective
                    && let Some(ring) = &self.audio_ring
                {
                    ring.clear();
                }
                info!(muted = now_muted, "toggled remote audio mute");
                self.flash_notice = Some((
                    if now_muted {
                        "已静音"
                    } else {
                        "音频开启"
                    }
                    .to_string(),
                    Instant::now(),
                ));
                self.last_hotkey_time = Instant::now();
            }
            _ => {}
        }
    }

    fn handle_cursor_moved(&mut self, position: PhysicalPosition<f64>) {
        self.last_cursor_pos = Some(position);
        if !self.is_focused || self.view_only || self.hotkey_mod_down {
            return;
        }
        let Some(view_size) = self.current_view_size() else {
            return;
        };
        let buf_size = (self.frame_width, self.frame_height);
        let dragging = self.input_state.buttons.iter().any(|&pressed| pressed);
        let now = Instant::now();
        if let Some((nx, ny)) = map_viewport_cursor_to_normalized_with_mode(
            position.x as f32,
            position.y as f32,
            view_size,
            buf_size,
            self.view_scale_mode,
            dragging,
        ) && let Some((sx, sy)) = self.input_state.mouse.on_move(nx, ny, now)
        {
            debug!(
                mx = position.x,
                my = position.y,
                view_w = view_size.0,
                view_h = view_size.1,
                buf_w = buf_size.0,
                buf_h = buf_size.1,
                mode = ?self.view_scale_mode,
                nx = sx,
                ny = sy,
                dragging,
                "mapped viewport cursor to normalized coordinates"
            );
            let _ = self
                .ctrl_tx
                .try_send(ControlMessage::Input(InputEvent::MouseMove {
                    x: sx,
                    y: sy,
                }));
            self.mark_user_input();
        }
    }

    fn handle_mouse_input(&mut self, state: ElementState, button: MouseButton) {
        let (idx, kind) = match button {
            MouseButton::Left => (0, MouseButtonKind::Left),
            MouseButton::Right => (1, MouseButtonKind::Right),
            MouseButton::Middle => (2, MouseButtonKind::Middle),
            _ => return,
        };
        let pressed = state == ElementState::Pressed;
        if pressed == self.input_state.buttons[idx] {
            return;
        }
        // 非焦点/仅观看/热键态下拒绝发起新按下，但松开事件始终透传以防卡键
        if pressed
            && (!self.is_focused
                || self.view_only
                || self.hotkey_mod_down
                || !self.cursor_in_viewport())
        {
            return;
        }
        let now = Instant::now();
        if let Some((sx, sy)) = self.input_state.mouse.flush_pending(now) {
            let _ = self
                .prio_tx
                .try_send(ControlMessage::Input(InputEvent::MouseMove {
                    x: sx,
                    y: sy,
                }));
        }
        self.input_state.buttons[idx] = pressed;
        let _ = self
            .prio_tx
            .try_send(ControlMessage::Input(InputEvent::MouseButton {
                button: kind,
                pressed,
            }));
        self.mark_user_input();
    }

    fn handle_mouse_wheel(&mut self, delta: MouseScrollDelta) {
        if !self.is_focused
            || self.view_only
            || self.hotkey_mod_down
            || !self.cursor_in_viewport()
        {
            return;
        }
        let scale_factor = self
            .viewport
            .as_ref()
            .map(|vp| vp.window.scale_factor())
            .unwrap_or(1.0);
        let (raw_dx, raw_dy) = match delta {
            MouseScrollDelta::LineDelta(x, y) => (x, y),
            MouseScrollDelta::PixelDelta(pos) => {
                let denom = (20.0 * scale_factor).max(1.0);
                ((pos.x / denom) as f32, (pos.y / denom) as f32)
            }
        };
        let host_os = self.current_host_os();
        if let Some((dx, dy)) =
            self.input_state
                .scroll
                .normalize(raw_dx, raw_dy, self.client_os, host_os)
        {
            let now = Instant::now();
            if let Some((mx, my)) = self.input_state.mouse.flush_pending(now) {
                let _ = self
                    .ctrl_tx
                    .try_send(ControlMessage::Input(InputEvent::MouseMove {
                        x: mx,
                        y: my,
                    }));
            }
            let _ = self
                .ctrl_tx
                .try_send(ControlMessage::Input(InputEvent::MouseWheel { dx, dy }));
            self.mark_user_input();
        }
    }

    fn handle_keyboard_input(
        &mut self,
        event: winit::event::KeyEvent,
        event_loop: &ActiveEventLoop,
    ) {
        let PhysicalKey::Code(phys) = event.physical_key else {
            return;
        };
        let pressed = event.state == ElementState::Pressed;
        if is_hotkey_modifier_key(phys) {
            self.hotkey_mod_down = pressed;
            return;
        }
        if self.hotkey_mod_down {
            if pressed && !event.repeat {
                self.handle_hotkey(phys, event_loop);
            }
            return;
        }
        let mapper = self.current_mapper();
        let fallback_code = map_winit_key(phys).map(|k| mapper.map_key(k));
        if self.supports_scancode_v2()
            && let Some(raw_hid) = map_winit_to_hid(phys)
        {
            let remote_hid = mapper.map_hid(raw_hid);
            if pressed {
                if !self.is_focused || self.view_only {
                    return;
                }
                // 普通键允许按住自动连发（方向键/退格等），修饰键抑制重复按下
                if event.repeat && hid::is_modifier(remote_hid) {
                    return;
                }
                self.input_state.pressed_remote_hids.insert(remote_hid);
                let _ = self
                    .prio_tx
                    .try_send(ControlMessage::Input(InputEvent::PhysicalKey {
                        hid: remote_hid,
                        pressed: true,
                        fallback: fallback_code,
                    }));
                self.mark_user_input();
            } else if self.input_state.pressed_remote_hids.remove(&remote_hid) {
                let _ = self
                    .prio_tx
                    .try_send(ControlMessage::Input(InputEvent::PhysicalKey {
                        hid: remote_hid,
                        pressed: false,
                        fallback: fallback_code,
                    }));
                self.mark_user_input();
            }
            return;
        }
        // 兼容旧版 v0.1.6 被控端：自动回退为逻辑 KeyCode 事件
        let Some(remote_code) = fallback_code else {
            return;
        };
        if pressed {
            if !self.is_focused || self.view_only || event.repeat {
                return;
            }
            if self.input_state.pressed_remote_keys.insert(remote_code) {
                let _ = self
                    .prio_tx
                    .try_send(ControlMessage::Input(InputEvent::Key {
                        key: remote_code,
                        pressed: true,
                    }));
                self.mark_user_input();
            }
        } else if self.input_state.pressed_remote_keys.remove(&remote_code) {
            let _ = self
                .prio_tx
                .try_send(ControlMessage::Input(InputEvent::Key {
                    key: remote_code,
                    pressed: false,
                }));
            self.mark_user_input();
        }
    }
}

impl ApplicationHandler for ViewerApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.viewport.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("MeshDesk 远控 - 正在连接...")
            .with_inner_size(LogicalSize::new(
                self.frame_width as u32,
                self.frame_height as u32,
            ))
            .with_resizable(true);
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(err) => {
                self.init_error = Some(format!("failed to create native client window: {err}"));
                self.stop_flag.store(true, Ordering::Relaxed);
                event_loop.exit();
                return;
            }
        };
        window.set_ime_allowed(false);
        let context = match SoftbufferContext::new(Arc::clone(&window)) {
            Ok(c) => c,
            Err(err) => {
                self.init_error = Some(format!("failed to create softbuffer context: {err}"));
                self.stop_flag.store(true, Ordering::Relaxed);
                event_loop.exit();
                return;
            }
        };
        let surface = match SoftbufferSurface::new(&context, Arc::clone(&window)) {
            Ok(s) => s,
            Err(err) => {
                self.init_error = Some(format!("failed to create softbuffer surface: {err}"));
                self.stop_flag.store(true, Ordering::Relaxed);
                event_loop.exit();
                return;
            }
        };
        window.request_redraw();
        self.viewport = Some(ViewportSurface {
            surface,
            _context: context,
            window,
            surface_size: (0, 0),
        });
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.release_all_inputs();
                self.stop_flag.store(true, Ordering::Relaxed);
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => {
                self.present_frame();
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.input_state.mouse.reset();
                self.needs_redraw = true;
                let is_self_snap = self.viewport.as_ref().is_some_and(|vp| {
                    let scale = vp.window.scale_factor().max(0.5);
                    let log = vp.window.inner_size().to_logical::<f64>(scale);
                    let lw = log.width.round() as u32;
                    let lh = log.height.round() as u32;
                    self.last_snapped_logical
                        .is_some_and(|(sw, sh)| lw.abs_diff(sw) <= 2 && lh.abs_diff(sh) <= 2)
                });
                if is_self_snap {
                    self.last_snapped_logical = None;
                } else {
                    self.last_resize_at = Some(Instant::now());
                }
                self.pending_viewport_sync_at = Some(Instant::now());
            }
            WindowEvent::Focused(focused) => {
                self.is_focused = focused;
                if !focused {
                    self.hotkey_mod_down = false;
                    self.release_all_inputs();
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                let mapper = self.current_mapper();
                let supports_v2 = self.supports_scancode_v2();
                self.input_state.reconcile_modifiers(
                    modifiers.state(),
                    mapper,
                    &self.prio_tx,
                    supports_v2,
                );
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.handle_cursor_moved(position);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.handle_mouse_input(state, button);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.handle_mouse_wheel(delta);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.handle_keyboard_input(event, event_loop);
            }
            WindowEvent::DroppedFile(path) => {
                if self.view_only {
                    self.flash_notice =
                        Some(("仅观看模式已禁止拖入上传".to_string(), Instant::now()));
                    return;
                }
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|n| !n.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| path.display().to_string());
                match self.drop_tx.try_send(path) {
                    Ok(()) => {
                        self.flash_notice =
                            Some((format!("已加入上传队列: {name}"), Instant::now()));
                    }
                    Err(_) => {
                        self.flash_notice =
                            Some(("上传队列已满，请稍后再拖入".to_string(), Instant::now()));
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.stop_flag.load(Ordering::Relaxed) {
            self.release_all_inputs();
            event_loop.exit();
            return;
        }

        let _ = self.current_host_os();

        if let Some(frame) = self.display_slot.try_take() {
            let dims_changed = frame.width != self.frame_width || frame.height != self.frame_height;
            let prev_aspect = if self.frame_height > 0 {
                self.frame_width as f64 / self.frame_height as f64
            } else {
                0.0
            };
            if dims_changed {
                self.input_state.mouse.reset();
            }
            let old_buf = std::mem::replace(&mut self.framebuffer, frame.xrgb);
            self.recycle_slot.push(old_buf);
            self.frame_width = frame.width;
            self.frame_height = frame.height;
            self.fps_frames += 1;
            self.needs_redraw = true;

            if !self.initial_fit_applied {
                self.initial_fit_applied = true;
                self.request_aspect_snap(true);
                if let Some((pw, ph)) = self.preferred_remote_resolution
                    && self.supports_display_v2()
                {
                    let scale_x100 = self
                        .viewport
                        .as_ref()
                        .map(|vp| (vp.window.scale_factor().max(0.5) * 100.0).round() as u16)
                        .unwrap_or(100)
                        .clamp(50, 500);
                    let cap = if self.initial_max_width == 0 {
                        3840
                    } else {
                        self.initial_max_width.clamp(640, 3840)
                    };
                    let enc_w = pw.clamp(640, cap);
                    if self
                        .prio_tx
                        .try_send(ControlMessage::SetViewport {
                            logical_width: pw,
                            logical_height: ph,
                            scale_factor_x100: scale_x100,
                            encode_max_width: enc_w,
                            request_host_mode_match: true,
                        })
                        .is_ok()
                    {
                        self.match_host_display_mode = true;
                        self.last_sent_host_mode_logical = Some((pw, ph));
                    }
                } else if self.match_host_display_mode && self.supports_display_v2() {
                    self.maybe_sync_dynamic_viewport(true);
                } else {
                    self.pending_viewport_sync_at = Some(Instant::now());
                }
            } else if dims_changed && self.frame_height > 0 {
                let new_aspect = self.frame_width as f64 / self.frame_height as f64;
                if prev_aspect > 0.0 && ((new_aspect - prev_aspect) / prev_aspect).abs() > 0.02 {
                    self.last_resize_at = Some(Instant::now());
                }
            }
        }

        if self
            .last_resize_at
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(200))
        {
            self.last_resize_at = None;
            self.request_aspect_snap(false);
        }

        if self
            .pending_viewport_sync_at
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(300))
        {
            self.pending_viewport_sync_at = None;
            self.maybe_sync_dynamic_viewport(false);
        }

        if self.fps_timer.elapsed() >= Duration::from_secs(1) {
            self.update_title();
        }

        if self.needs_redraw
            && let Some(vp) = &self.viewport
        {
            vp.window.request_redraw();
            self.needs_redraw = false;
        }

        event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + self.poll_interval));
    }
}

/// 将 `winit::keyboard::KeyCode` 映射为标准 USB HID Usage Page 0x07 物理键码。
fn map_winit_to_hid(key: WinitKeyCode) -> Option<u16> {
    Some(match key {
        WinitKeyCode::KeyA => 0x04,
        WinitKeyCode::KeyB => 0x05,
        WinitKeyCode::KeyC => 0x06,
        WinitKeyCode::KeyD => 0x07,
        WinitKeyCode::KeyE => 0x08,
        WinitKeyCode::KeyF => 0x09,
        WinitKeyCode::KeyG => 0x0A,
        WinitKeyCode::KeyH => 0x0B,
        WinitKeyCode::KeyI => 0x0C,
        WinitKeyCode::KeyJ => 0x0D,
        WinitKeyCode::KeyK => 0x0E,
        WinitKeyCode::KeyL => 0x0F,
        WinitKeyCode::KeyM => 0x10,
        WinitKeyCode::KeyN => 0x11,
        WinitKeyCode::KeyO => 0x12,
        WinitKeyCode::KeyP => 0x13,
        WinitKeyCode::KeyQ => 0x14,
        WinitKeyCode::KeyR => 0x15,
        WinitKeyCode::KeyS => 0x16,
        WinitKeyCode::KeyT => 0x17,
        WinitKeyCode::KeyU => 0x18,
        WinitKeyCode::KeyV => 0x19,
        WinitKeyCode::KeyW => 0x1A,
        WinitKeyCode::KeyX => 0x1B,
        WinitKeyCode::KeyY => 0x1C,
        WinitKeyCode::KeyZ => 0x1D,
        WinitKeyCode::Digit1 => 0x1E,
        WinitKeyCode::Digit2 => 0x1F,
        WinitKeyCode::Digit3 => 0x20,
        WinitKeyCode::Digit4 => 0x21,
        WinitKeyCode::Digit5 => 0x22,
        WinitKeyCode::Digit6 => 0x23,
        WinitKeyCode::Digit7 => 0x24,
        WinitKeyCode::Digit8 => 0x25,
        WinitKeyCode::Digit9 => 0x26,
        WinitKeyCode::Digit0 => 0x27,
        WinitKeyCode::Enter => 0x28,
        WinitKeyCode::Escape => 0x29,
        WinitKeyCode::Backspace => 0x2A,
        WinitKeyCode::Tab => 0x2B,
        WinitKeyCode::Space => 0x2C,
        WinitKeyCode::Minus => 0x2D,
        WinitKeyCode::Equal => 0x2E,
        WinitKeyCode::BracketLeft => 0x2F,
        WinitKeyCode::BracketRight => 0x30,
        WinitKeyCode::Backslash => 0x31,
        WinitKeyCode::Semicolon => 0x33,
        WinitKeyCode::Quote => 0x34,
        WinitKeyCode::Backquote => 0x35,
        WinitKeyCode::Comma => 0x36,
        WinitKeyCode::Period => 0x37,
        WinitKeyCode::Slash => 0x38,
        WinitKeyCode::CapsLock => 0x39,
        WinitKeyCode::F1 => 0x3A,
        WinitKeyCode::F2 => 0x3B,
        WinitKeyCode::F3 => 0x3C,
        WinitKeyCode::F4 => 0x3D,
        WinitKeyCode::F5 => 0x3E,
        WinitKeyCode::F6 => 0x3F,
        WinitKeyCode::F7 => 0x40,
        WinitKeyCode::F8 => 0x41,
        WinitKeyCode::F9 => 0x42,
        WinitKeyCode::F10 => 0x43,
        WinitKeyCode::F11 => 0x44,
        WinitKeyCode::F12 => 0x45,
        WinitKeyCode::PrintScreen => 0x46,
        WinitKeyCode::ScrollLock => 0x47,
        WinitKeyCode::Pause => 0x48,
        WinitKeyCode::Insert => 0x49,
        WinitKeyCode::Home => 0x4A,
        WinitKeyCode::PageUp => 0x4B,
        WinitKeyCode::Delete => 0x4C,
        WinitKeyCode::End => 0x4D,
        WinitKeyCode::PageDown => 0x4E,
        WinitKeyCode::ArrowRight => 0x4F,
        WinitKeyCode::ArrowLeft => 0x50,
        WinitKeyCode::ArrowDown => 0x51,
        WinitKeyCode::ArrowUp => 0x52,
        WinitKeyCode::NumLock => 0x53,
        WinitKeyCode::NumpadDivide => 0x54,
        WinitKeyCode::NumpadMultiply => 0x55,
        WinitKeyCode::NumpadSubtract => 0x56,
        WinitKeyCode::NumpadAdd => 0x57,
        WinitKeyCode::NumpadEnter => 0x58,
        WinitKeyCode::Numpad1 => 0x59,
        WinitKeyCode::Numpad2 => 0x5A,
        WinitKeyCode::Numpad3 => 0x5B,
        WinitKeyCode::Numpad4 => 0x5C,
        WinitKeyCode::Numpad5 => 0x5D,
        WinitKeyCode::Numpad6 => 0x5E,
        WinitKeyCode::Numpad7 => 0x5F,
        WinitKeyCode::Numpad8 => 0x60,
        WinitKeyCode::Numpad9 => 0x61,
        WinitKeyCode::Numpad0 => 0x62,
        WinitKeyCode::NumpadDecimal => 0x63,
        WinitKeyCode::ControlLeft => hid::CONTROL_LEFT,
        WinitKeyCode::ShiftLeft => hid::SHIFT_LEFT,
        WinitKeyCode::AltLeft => hid::ALT_LEFT,
        WinitKeyCode::SuperLeft => hid::SUPER_LEFT,
        WinitKeyCode::ControlRight => hid::CONTROL_RIGHT,
        WinitKeyCode::ShiftRight => hid::SHIFT_RIGHT,
        WinitKeyCode::AltRight => hid::ALT_RIGHT,
        WinitKeyCode::SuperRight => hid::SUPER_RIGHT,
        _ => return None,
    })
}

fn map_winit_key(key: WinitKeyCode) -> Option<KeyCode> {
    Some(match key {
        WinitKeyCode::KeyA => KeyCode::Char('a'),
        WinitKeyCode::KeyB => KeyCode::Char('b'),
        WinitKeyCode::KeyC => KeyCode::Char('c'),
        WinitKeyCode::KeyD => KeyCode::Char('d'),
        WinitKeyCode::KeyE => KeyCode::Char('e'),
        WinitKeyCode::KeyF => KeyCode::Char('f'),
        WinitKeyCode::KeyG => KeyCode::Char('g'),
        WinitKeyCode::KeyH => KeyCode::Char('h'),
        WinitKeyCode::KeyI => KeyCode::Char('i'),
        WinitKeyCode::KeyJ => KeyCode::Char('j'),
        WinitKeyCode::KeyK => KeyCode::Char('k'),
        WinitKeyCode::KeyL => KeyCode::Char('l'),
        WinitKeyCode::KeyM => KeyCode::Char('m'),
        WinitKeyCode::KeyN => KeyCode::Char('n'),
        WinitKeyCode::KeyO => KeyCode::Char('o'),
        WinitKeyCode::KeyP => KeyCode::Char('p'),
        WinitKeyCode::KeyQ => KeyCode::Char('q'),
        WinitKeyCode::KeyR => KeyCode::Char('r'),
        WinitKeyCode::KeyS => KeyCode::Char('s'),
        WinitKeyCode::KeyT => KeyCode::Char('t'),
        WinitKeyCode::KeyU => KeyCode::Char('u'),
        WinitKeyCode::KeyV => KeyCode::Char('v'),
        WinitKeyCode::KeyW => KeyCode::Char('w'),
        WinitKeyCode::KeyX => KeyCode::Char('x'),
        WinitKeyCode::KeyY => KeyCode::Char('y'),
        WinitKeyCode::KeyZ => KeyCode::Char('z'),
        WinitKeyCode::Digit0 | WinitKeyCode::Numpad0 => KeyCode::Char('0'),
        WinitKeyCode::Digit1 | WinitKeyCode::Numpad1 => KeyCode::Char('1'),
        WinitKeyCode::Digit2 | WinitKeyCode::Numpad2 => KeyCode::Char('2'),
        WinitKeyCode::Digit3 | WinitKeyCode::Numpad3 => KeyCode::Char('3'),
        WinitKeyCode::Digit4 | WinitKeyCode::Numpad4 => KeyCode::Char('4'),
        WinitKeyCode::Digit5 | WinitKeyCode::Numpad5 => KeyCode::Char('5'),
        WinitKeyCode::Digit6 | WinitKeyCode::Numpad6 => KeyCode::Char('6'),
        WinitKeyCode::Digit7 | WinitKeyCode::Numpad7 => KeyCode::Char('7'),
        WinitKeyCode::Digit8 | WinitKeyCode::Numpad8 => KeyCode::Char('8'),
        WinitKeyCode::Digit9 | WinitKeyCode::Numpad9 => KeyCode::Char('9'),
        WinitKeyCode::Minus | WinitKeyCode::NumpadSubtract => KeyCode::Char('-'),
        WinitKeyCode::Equal => KeyCode::Char('='),
        WinitKeyCode::NumpadAdd => KeyCode::Char('+'),
        WinitKeyCode::NumpadMultiply => KeyCode::Char('*'),
        WinitKeyCode::BracketLeft => KeyCode::Char('['),
        WinitKeyCode::BracketRight => KeyCode::Char(']'),
        WinitKeyCode::Backslash => KeyCode::Char('\\'),
        WinitKeyCode::Semicolon => KeyCode::Char(';'),
        WinitKeyCode::Quote => KeyCode::Char('\''),
        WinitKeyCode::Comma => KeyCode::Char(','),
        WinitKeyCode::Period | WinitKeyCode::NumpadDecimal => KeyCode::Char('.'),
        WinitKeyCode::Slash | WinitKeyCode::NumpadDivide => KeyCode::Char('/'),
        WinitKeyCode::Backquote => KeyCode::Char('`'),
        WinitKeyCode::Enter | WinitKeyCode::NumpadEnter => KeyCode::Enter,
        WinitKeyCode::Tab => KeyCode::Tab,
        WinitKeyCode::Backspace => KeyCode::Backspace,
        WinitKeyCode::Escape => KeyCode::Escape,
        WinitKeyCode::Space => KeyCode::Space,
        WinitKeyCode::ArrowLeft => KeyCode::Left,
        WinitKeyCode::ArrowRight => KeyCode::Right,
        WinitKeyCode::ArrowUp => KeyCode::Up,
        WinitKeyCode::ArrowDown => KeyCode::Down,
        WinitKeyCode::Home => KeyCode::Home,
        WinitKeyCode::End => KeyCode::End,
        WinitKeyCode::PageUp => KeyCode::PageUp,
        WinitKeyCode::PageDown => KeyCode::PageDown,
        WinitKeyCode::Delete => KeyCode::Delete,
        WinitKeyCode::Insert => KeyCode::Insert,
        WinitKeyCode::CapsLock => KeyCode::CapsLock,
        WinitKeyCode::PrintScreen => KeyCode::PrintScreen,
        WinitKeyCode::Pause => KeyCode::Pause,
        WinitKeyCode::NumLock => KeyCode::NumLock,
        WinitKeyCode::ScrollLock => KeyCode::ScrollLock,
        WinitKeyCode::ShiftLeft | WinitKeyCode::ShiftRight => KeyCode::Shift,
        WinitKeyCode::ControlLeft | WinitKeyCode::ControlRight => KeyCode::Control,
        WinitKeyCode::AltLeft | WinitKeyCode::AltRight => KeyCode::Alt,
        WinitKeyCode::SuperLeft | WinitKeyCode::SuperRight => KeyCode::Meta,
        WinitKeyCode::F1 => KeyCode::F(1),
        WinitKeyCode::F2 => KeyCode::F(2),
        WinitKeyCode::F3 => KeyCode::F(3),
        WinitKeyCode::F4 => KeyCode::F(4),
        WinitKeyCode::F5 => KeyCode::F(5),
        WinitKeyCode::F6 => KeyCode::F(6),
        WinitKeyCode::F7 => KeyCode::F(7),
        WinitKeyCode::F8 => KeyCode::F(8),
        WinitKeyCode::F9 => KeyCode::F(9),
        WinitKeyCode::F10 => KeyCode::F(10),
        WinitKeyCode::F11 => KeyCode::F(11),
        WinitKeyCode::F12 => KeyCode::F(12),
        _ => return None,
    })
}
