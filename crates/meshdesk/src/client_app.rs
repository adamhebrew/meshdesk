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
    abr::{AudioAutoMuteAction, AudioAutoMuteGuard},
    audio::{decode_ima_adpcm_mono, spawn_audio_playback_thread},
    clipboard::ClipboardState,
    codec::{
        DecodedDisplayFrame, H264Decoder, RecoveryDecision, VideoRecoveryTracker, VideoWatchdog,
        WatchdogAction,
    },
    freshness::FreshnessSlot,
    input::{
        CrossPlatformKeyMapper, KeymapMode, MouseCoalescer, ScrollNormalizer,
        map_viewport_cursor_to_normalized,
    },
};
use meshdesk_proto::{
    ALPN, ALPN_AUDIO, ALPN_FILE, AUDIO_CODEC_ADPCM_IMA, AudioStartRequest, AudioStartResponse,
    ControlMessage, HostDesktopState, InputEvent, KeyCode, MouseButtonKind, PlatformOs,
    VideoFrameHeader, read_audio_frame, read_frame, read_video_frame, write_frame,
};
use meshdesk_transport::{
    TransportConfig, bind_endpoint,
    path::{ActivePathKind, inspect_active_path},
    resolve_target_addr,
    storage::{StorageGovernance, StoragePolicy},
};
use minifb::{Key, MouseButton, MouseMode, ScaleMode, Window, WindowOptions};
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
fn is_hotkey_modifier_down(window: &Window) -> bool {
    #[cfg(target_os = "macos")]
    {
        window.is_key_down(Key::RightAlt)
    }
    #[cfg(not(target_os = "macos"))]
    {
        window.is_key_down(Key::RightCtrl)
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

/// 窗口焦点检测：规避 minifb 0.29 在 macOS 上 `Window::is_active()` 返回值取反的上游缺陷（#414）。
/// macOS 上 Cocoa 仅在窗口激活时投递点击/键盘事件，配合非拖拽期视口边界过滤即可隔离窗口外与黑边悬停。
fn is_window_focused(window: &Window) -> bool {
    #[cfg(target_os = "macos")]
    {
        let _ = window;
        true
    }
    #[cfg(not(target_os = "macos"))]
    {
        window.is_active()
    }
}

/// 读取当前主控窗口内容区的实时逻辑尺寸与同源光标坐标（左上角原点）。
/// 在 macOS 上直接从同一个 `NSWindow.contentView` 同步查询 `bounds`、`isFlipped` 与
/// `mouseLocationOutsideOfEventStream` + `convertPoint:fromView:nil`，彻底消除 `minifb 0.29`
/// 全屏/缩放后内部缓存高度陈旧导致 `get_unscaled_mouse_pos()` Y 轴整体上移的问题；
/// 其他平台或查询失败时安全回退 `window.get_size()` 与 `window.get_unscaled_mouse_pos(MouseMode::Pass)`。
struct LiveViewportCursor {
    view_size: (usize, usize),
    cursor: Option<(f32, f32)>,
}

fn live_viewport_and_cursor(window: &Window) -> LiveViewportCursor {
    #[cfg(target_os = "macos")]
    {
        if let Some(res) = macos_live_viewport_and_cursor(window) {
            return res;
        }
    }
    LiveViewportCursor {
        view_size: window.get_size(),
        cursor: window.get_unscaled_mouse_pos(MouseMode::Pass),
    }
}

#[cfg(target_os = "macos")]
fn macos_live_viewport_and_cursor(window: &Window) -> Option<LiveViewportCursor> {
    use std::ffi::{c_char, c_void};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSRect {
        origin: NSPoint,
        size: NSSize,
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn sel_registerName(str: *const c_char) -> *const c_void;
        fn objc_msgSend();
        #[cfg(target_arch = "x86_64")]
        fn objc_msgSend_stret();
    }

    let ns_window = window.get_window_handle();
    if ns_window.is_null() {
        return None;
    }

    // SAFETY: `get_window_handle()` 在 macOS 上返回有效的 `NSWindow*`；此处在主线程（窗口事件循环）
    // 仅调用只读 AppKit 查询（`contentView` / `bounds` / `isFlipped` / `mouseLocationOutsideOfEventStream` /
    // `convertPoint:fromView:`），`NSPoint` 为 16 字节双精度结构，在 aarch64 与 x86_64 上均走 `objc_msgSend`。
    unsafe {
        let sel_content_view = sel_registerName(c"contentView".as_ptr());
        let sel_bounds = sel_registerName(c"bounds".as_ptr());
        let sel_is_flipped = sel_registerName(c"isFlipped".as_ptr());
        let sel_mouse_loc = sel_registerName(c"mouseLocationOutsideOfEventStream".as_ptr());
        let sel_convert_pt = sel_registerName(c"convertPoint:fromView:".as_ptr());

        let send_fn: unsafe extern "C" fn() = objc_msgSend;
        let msg_send_ptr: unsafe extern "C" fn(*mut c_void, *const c_void) -> *mut c_void =
            std::mem::transmute::<
                unsafe extern "C" fn(),
                unsafe extern "C" fn(*mut c_void, *const c_void) -> *mut c_void,
            >(send_fn);
        let content_view = msg_send_ptr(ns_window, sel_content_view);
        if content_view.is_null() {
            return None;
        }

        #[cfg(target_arch = "x86_64")]
        let send_rect_fn: unsafe extern "C" fn() = objc_msgSend_stret;
        #[cfg(not(target_arch = "x86_64"))]
        let send_rect_fn: unsafe extern "C" fn() = objc_msgSend;

        let msg_send_rect: unsafe extern "C" fn(*mut c_void, *const c_void) -> NSRect =
            std::mem::transmute::<
                unsafe extern "C" fn(),
                unsafe extern "C" fn(*mut c_void, *const c_void) -> NSRect,
            >(send_rect_fn);
        let rect = msg_send_rect(content_view, sel_bounds);
        if !rect.size.width.is_finite()
            || !rect.size.height.is_finite()
            || rect.size.width < 1.0
            || rect.size.height < 1.0
        {
            return None;
        }

        let msg_send_bool: unsafe extern "C" fn(*mut c_void, *const c_void) -> i8 =
            std::mem::transmute::<
                unsafe extern "C" fn(),
                unsafe extern "C" fn(*mut c_void, *const c_void) -> i8,
            >(send_fn);
        let is_flipped = msg_send_bool(content_view, sel_is_flipped) != 0;

        let msg_send_pt: unsafe extern "C" fn(*mut c_void, *const c_void) -> NSPoint =
            std::mem::transmute::<
                unsafe extern "C" fn(),
                unsafe extern "C" fn(*mut c_void, *const c_void) -> NSPoint,
            >(send_fn);
        let win_pt = msg_send_pt(ns_window, sel_mouse_loc);

        let msg_send_convert: unsafe extern "C" fn(
            *mut c_void,
            *const c_void,
            NSPoint,
            *mut c_void,
        ) -> NSPoint = std::mem::transmute::<
            unsafe extern "C" fn(),
            unsafe extern "C" fn(*mut c_void, *const c_void, NSPoint, *mut c_void) -> NSPoint,
        >(send_fn);
        let view_pt = msg_send_convert(content_view, sel_convert_pt, win_pt, std::ptr::null_mut());

        let cursor = meshdesk_media::input::cocoa_view_point_to_top_left(
            view_pt.x,
            view_pt.y,
            rect.origin.x,
            rect.origin.y,
            rect.size.height,
            is_flipped,
        );
        Some(LiveViewportCursor {
            view_size: (
                rect.size.width.round() as usize,
                rect.size.height.round() as usize,
            ),
            cursor,
        })
    }
}

#[derive(Default)]
struct ClientInputState {
    mouse: MouseCoalescer,
    scroll: ScrollNormalizer,
    buttons: [bool; 3],
    pressed_remote_keys: HashSet<KeyCode>,
}

impl ClientInputState {
    /// 切入仅观看模式、窗口失焦或切换键位模式时自动释放所有已按下的远端键鼠，避免被控端卡键。
    fn release_all(&mut self, prio_tx: &mpsc::Sender<ControlMessage>) {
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
        for code in self.pressed_remote_keys.drain() {
            let _ = prio_tx.try_send(ControlMessage::Input(InputEvent::Key {
                key: code,
                pressed: false,
            }));
        }
        self.mouse.reset();
        self.scroll.reset();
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
    let shared_notice: Arc<Mutex<Option<(String, Instant)>>> = Arc::new(Mutex::new(None));
    let live_fps = Arc::new(AtomicU32::new(0));
    let clipboard_state = ClipboardState::shared();
    // 高优先级控制信令通道（IDR 请求、切屏、剪贴板）与高频输入事件通道物理隔离，避免鼠标移动洪泛挤丢关键帧请求
    let (prio_tx, mut prio_rx) = mpsc::channel::<ControlMessage>(64);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlMessage>(256);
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
                let reuse_buf = dec_recycle.try_take().unwrap_or_default();
                match decoder.decode_to_display_into(
                    pkt.header.frame_id,
                    pkt.header.pts_us,
                    &pkt.payload,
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
    let net_notice = Arc::clone(&shared_notice);
    let net_fps = Arc::clone(&live_fps);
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
                                    monitor_index,
                                    monitor_count,
                                    host_os,
                                    ..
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
                                    info!(
                                        width,
                                        height,
                                        fps,
                                        %codec,
                                        monitor_index,
                                        monitor_count,
                                        ?host_os,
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

    let client_os = PlatformOs::current();
    let mut keymap_mode = KeymapMode::Smart;
    let mut last_host_os = PlatformOs::Unknown;
    let mut view_only = cfg.view_only;
    let mut input_state = ClientInputState::default();
    let mut was_active = true;
    let mut last_hotkey_time = Instant::now() - Duration::from_secs(1);
    let mut last_wake_hotkey: Option<Instant> = None;
    let mut flash_notice: Option<(String, Instant)> = None;

    let mut fps_frames = 0u32;
    let mut fps_timer = Instant::now();

    while window.is_open() && !stop_flag.load(Ordering::Relaxed) {
        let host_os = remote_host_os
            .lock()
            .map(|os| *os)
            .unwrap_or(PlatformOs::Unknown);
        if host_os != last_host_os {
            input_state.release_all(&prio_tx);
            last_host_os = host_os;
        }
        let mapper = CrossPlatformKeyMapper::new(client_os, host_os, keymap_mode);

        let hotkey_mod = is_hotkey_modifier_down(&window);
        if hotkey_mod {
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
                    let _ = prio_tx.try_send(ControlMessage::SwitchMonitor { monitor_index: idx });
                    input_state.mouse.reset();
                    last_hotkey_time = Instant::now();
                } else if window.is_key_down(Key::R) {
                    let _ = prio_tx.try_send(ControlMessage::RequestKeyframe);
                    flash_notice = Some(("已刷新关键帧".to_string(), Instant::now()));
                    last_hotkey_time = Instant::now();
                } else if window.is_key_down(Key::W) {
                    let double_tap = last_wake_hotkey
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(4));
                    if double_tap || prio_tx.try_send(ControlMessage::WakeHost).is_err() {
                        manual_reconnect_flag.store(true, Ordering::Relaxed);
                        last_wake_hotkey = None;
                        flash_notice = Some(("正在窗口内强制重连唤醒...".to_string(), Instant::now()));
                    } else {
                        last_wake_hotkey = Some(Instant::now());
                        flash_notice = Some(("已发送唤醒指令（4秒内再按强制重连）".to_string(), Instant::now()));
                    }
                    last_hotkey_time = Instant::now();
                } else if window.is_key_down(Key::K) {
                    input_state.release_all(&prio_tx);
                    keymap_mode = keymap_mode.toggle();
                    info!(?keymap_mode, ?client_os, ?host_os, "toggled keymap mode");
                    flash_notice = Some((keymap_mode.label_zh().to_string(), Instant::now()));
                    last_hotkey_time = Instant::now();
                } else if window.is_key_down(Key::V) {
                    view_only = !view_only;
                    if view_only {
                        input_state.release_all(&prio_tx);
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
                    let now_muted = !manual_muted_flag.load(Ordering::Relaxed);
                    manual_muted_flag.store(now_muted, Ordering::Relaxed);
                    let effective = now_muted || auto_muted_flag.load(Ordering::Relaxed);
                    effective_muted_flag.store(effective, Ordering::Relaxed);
                    if effective
                        && let Some(ring) = &audio_ring
                    {
                        ring.clear();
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
            if frame.width != width || frame.height != height {
                input_state.mouse.reset();
            }
            let old_buf = std::mem::replace(&mut framebuffer, frame.xrgb);
            recycle_slot.push(old_buf);
            width = frame.width;
            height = frame.height;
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
            let host_tag = host_os.short_label();
            if !host_tag.is_empty() {
                badges.push_str(&format!(" [{host_tag}]"));
            }
            if mapper.is_cross_macos_pair() {
                badges.push_str(&format!(" [{}]", keymap_mode.label_zh()));
            }
            if dual_mode {
                badges.push_str(" [双端互控]");
            }
            if view_only {
                badges.push_str(" [仅观看]");
            }
            if host_desktop_locked.load(Ordering::Relaxed) {
                badges.push_str(" [已锁屏/安全桌面]");
            }
            if manual_muted_flag.load(Ordering::Relaxed) || !cfg.enable_audio {
                badges.push_str(" [静音]");
            } else if auto_muted_flag.load(Ordering::Relaxed) {
                badges.push_str(" [高延迟静音]");
            }
            if let Ok(mut shared) = shared_notice.lock()
                && let Some((msg, at)) = shared.take()
            {
                flash_notice = Some((msg, at));
            }
            let notice = match &flash_notice {
                Some((msg, at)) if at.elapsed() < Duration::from_secs(3) => format!(" · [{msg}]"),
                _ => {
                    flash_notice = None;
                    String::new()
                }
            };
            let drop_tag = if dropped > 0 {
                format!(" · 丢帧:{dropped}")
            } else {
                String::new()
            };
            let hk = hotkey_modifier_label();
            window.set_title(&format!(
                "MeshDesk · {width}×{height} · {net_info} · {current_fps}fps{drop_tag}{badges}{notice}  |  {hk}: 1-4切屏 S截图 V仅观看 M静音 R关键帧 W唤醒/重连 K键位 Esc退出"
            ));
        }

        window
            .update_with_buffer(&framebuffer, width, height)
            .context("failed to present framebuffer")?;

        let is_active = is_window_focused(&window);
        if was_active && !is_active {
            input_state.release_all(&prio_tx);
        }
        was_active = is_active;

        if is_active && !view_only && !hotkey_mod {
            let sent_input = forward_window_inputs(
                &window,
                (width, height),
                &mut input_state,
                mapper,
                &ctrl_tx,
                &prio_tx,
            );
            if sent_input {
                last_user_input_ms.store(
                    app_epoch.elapsed().as_millis() as u64 + 1,
                    Ordering::Relaxed,
                );
            }
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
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
                println!(
                    "Upload complete: {} ({}) in {:.2}s ({:.2} MiB/s, crc32={:08x})",
                    receipt.filename,
                    format_bytes(receipt.bytes),
                    elapsed,
                    mbps,
                    receipt.crc32
                );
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

fn forward_window_inputs(
    window: &Window,
    buf_size: (usize, usize),
    state: &mut ClientInputState,
    mapper: CrossPlatformKeyMapper,
    ctrl_tx: &mpsc::Sender<ControlMessage>,
    prio_tx: &mpsc::Sender<ControlMessage>,
) -> bool {
    let now = Instant::now();
    let (buf_w, buf_h) = buf_size;
    let LiveViewportCursor {
        view_size,
        cursor: raw_mouse,
    } = live_viewport_and_cursor(window);
    let dragging = state.buttons.iter().any(|&pressed| pressed);
    let mut sent = false;

    // 1) 使用与视图尺寸同源的实时视口坐标 + AspectRatioStretch 逆投影，彻底消除窗口与帧缓冲尺寸不一致、
    // macOS 全屏后 minifb 内部高度陈旧以及上下/左右黑边导致的鼠标偏移；
    // 非拖拽时移入黑边/窗口外自动忽略，按住拖拽时钳制到远端最近边界以保证拖选顺滑。
    let cursor_in_viewport = raw_mouse
        .and_then(|(mx, my)| map_viewport_cursor_to_normalized(mx, my, view_size, buf_size, false))
        .is_some();
    if let Some((mx, my)) = raw_mouse
        && let Some((nx, ny)) =
            map_viewport_cursor_to_normalized(mx, my, view_size, buf_size, dragging)
        && let Some((sx, sy)) = state.mouse.on_move(nx, ny, now)
    {
        let (minifb_w, minifb_h) = window.get_size();
        debug!(
            mx,
            my,
            view_w = view_size.0,
            view_h = view_size.1,
            minifb_w,
            minifb_h,
            buf_w,
            buf_h,
            nx = sx,
            ny = sy,
            dragging,
            "mapped viewport cursor to normalized coordinates"
        );
        let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::MouseMove {
            x: sx,
            y: sy,
        }));
        sent = true;
    }

    // 2) 离散点击/拖拽起止事件走高优先级 prio_tx，并在按键前强制 flush 挂起坐标确保点击零漂移；
    // 黑边/窗口外不发起新按下事件，但松开事件始终透传防止远端卡键。
    let buttons = [
        (MouseButton::Left, MouseButtonKind::Left),
        (MouseButton::Right, MouseButtonKind::Right),
        (MouseButton::Middle, MouseButtonKind::Middle),
    ];
    for (idx, (mb, kind)) in buttons.iter().enumerate() {
        let down = window.get_mouse_down(*mb);
        if down != state.buttons[idx] {
            if down && !cursor_in_viewport {
                continue;
            }
            if let Some((sx, sy)) = state.mouse.flush_pending(now) {
                let _ = prio_tx.try_send(ControlMessage::Input(InputEvent::MouseMove {
                    x: sx,
                    y: sy,
                }));
            }
            state.buttons[idx] = down;
            let _ = prio_tx.try_send(ControlMessage::Input(InputEvent::MouseButton {
                button: *kind,
                pressed: down,
            }));
            sent = true;
        }
    }

    // 3) 跨平台滚轮归一化（小数累加 + 方向统一 + 防滚飞限幅）
    if cursor_in_viewport
        && let Some((sx, sy)) = window.get_scroll_wheel()
        && let Some((dx, dy)) =
            state
                .scroll
                .normalize(sx, sy, mapper.client_os(), mapper.host_os())
    {
        if let Some((mx, my)) = state.mouse.flush_pending(now) {
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::MouseMove {
                x: mx,
                y: my,
            }));
        }
        let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::MouseWheel { dx, dy }));
        sent = true;
    }

    // 4) 跨平台键盘映射（追踪实际发给被控端的 KeyCode 集合，离散按键走高优先级 prio_tx 杜绝卡键）
    let current_remote_keys: HashSet<KeyCode> = window
        .get_keys()
        .into_iter()
        .filter_map(map_minifb_key)
        .map(|code| mapper.map_key(code))
        .collect();
    for code in current_remote_keys.difference(&state.pressed_remote_keys) {
        let _ = prio_tx.try_send(ControlMessage::Input(InputEvent::Key {
            key: *code,
            pressed: true,
        }));
        sent = true;
    }
    for code in state.pressed_remote_keys.difference(&current_remote_keys) {
        let _ = prio_tx.try_send(ControlMessage::Input(InputEvent::Key {
            key: *code,
            pressed: false,
        }));
        sent = true;
    }
    state.pressed_remote_keys = current_remote_keys;
    sent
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
        Key::Key0 | Key::NumPad0 => KeyCode::Char('0'),
        Key::Key1 | Key::NumPad1 => KeyCode::Char('1'),
        Key::Key2 | Key::NumPad2 => KeyCode::Char('2'),
        Key::Key3 | Key::NumPad3 => KeyCode::Char('3'),
        Key::Key4 | Key::NumPad4 => KeyCode::Char('4'),
        Key::Key5 | Key::NumPad5 => KeyCode::Char('5'),
        Key::Key6 | Key::NumPad6 => KeyCode::Char('6'),
        Key::Key7 | Key::NumPad7 => KeyCode::Char('7'),
        Key::Key8 | Key::NumPad8 => KeyCode::Char('8'),
        Key::Key9 | Key::NumPad9 => KeyCode::Char('9'),
        Key::Minus | Key::NumPadMinus => KeyCode::Char('-'),
        Key::Equal => KeyCode::Char('='),
        Key::NumPadPlus => KeyCode::Char('+'),
        Key::NumPadAsterisk => KeyCode::Char('*'),
        Key::LeftBracket => KeyCode::Char('['),
        Key::RightBracket => KeyCode::Char(']'),
        Key::Backslash => KeyCode::Char('\\'),
        Key::Semicolon => KeyCode::Char(';'),
        Key::Apostrophe => KeyCode::Char('\''),
        Key::Comma => KeyCode::Char(','),
        Key::Period | Key::NumPadDot => KeyCode::Char('.'),
        Key::Slash | Key::NumPadSlash => KeyCode::Char('/'),
        Key::Backquote => KeyCode::Char('`'),
        Key::Enter | Key::NumPadEnter => KeyCode::Enter,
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
