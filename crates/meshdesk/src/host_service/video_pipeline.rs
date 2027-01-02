use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use iroh::endpoint::Connection;
use meshdesk_media::{
    abr::{AdaptiveController, recommended_bitrate_kbps},
    capture::{CaptureOutcome, CapturedFrame, ScreenCapturer},
    codec_backend::{
        CodecBackendKind, CodecBackendPreference, create_video_encoder_for_codec,
        detect_preferred_backend_for,
    },
    convert::{ColorSpace, compute_target_dims},
    cursor::{CursorChangeFilter, capture_host_cursor},
    dirty_tiles::DirtyTileTracker,
    display_mode::{DisplayModeGuard, ModeSwitchOutcome, list_usable_display_modes},
    freshness::FreshnessSlot,
    i444_sharpen::{DEFAULT_STATIC_SHARPEN_DELAY, StaticSharpenScheduler, compute_sharpen_byte_budget, encode_i444_sharpen_rgba},
    input::MonitorBounds,
    power::{
        DisplayAwakeGuard, attach_thread_to_active_input_desktop, is_input_desktop_accessible,
        wake_display_now,
    },
    virtual_display::{
        VirtualDisplayGuard, VirtualDisplayOutcome, VirtualDisplaySpec,
        detect_virtual_display_capabilities, recover_stale_virtual_display,
    },
};
use meshdesk_proto::{
    CODEC_I444_SHARPEN, ChromaMode, ControlMessage, DISPLAY_PROTOCOL_V2_HOST_MODE,
    FLAG_COLOR_BT709_FULL, FLAG_KEYFRAME, HostDesktopState, INPUT_PROTOCOL_V2_SCANCODE,
    InputEvent, PlatformOs, RemoteDisplayModeInfo, VIDEO_CAP_CHROMA_444, VIDEO_CAP_CLIPBOARD_IMAGE, VIDEO_CAP_CURSOR_LAYER,
    VideoCodecKind, VideoFrameHeader, negotiate_video_stream,
};
use meshdesk_transport::config::default_data_dir;
use tokio::sync::{Notify, mpsc as tokio_mpsc};
use tracing::{debug, error, info, warn};

use super::datagram::CaptureWakeSignal;
use super::session_guard::{PanicExitGuard, PipelineExitSignal};
use super::video_sender::{OutgoingVideoFrame, spawn_video_sender_task};

/// 输入注入线程接收的控制命令。
pub enum InputCommand {
    Event(InputEvent),
    UpdateBounds(MonitorBounds),
}

/// 视频推流初始化参数（由主控端 `StartStream` 与被控端默认配置合并而来）。
#[derive(Debug, Clone, Copy)]
pub struct VideoPipelineParams {
    pub max_width: u16,
    pub fps: u8,
    pub bitrate_kbps: u32,
    pub monitor_index: usize,
    pub default_monitor: usize,
    pub default_bitrate_kbps: u32,
    pub color_bt709_full: bool,
    pub codec_backend: CodecBackendPreference,
    pub client_video_caps: u32,
}

/// 探测本机显示器后确定的初始推流元信息。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InitialStreamLayout {
    pub enc_width: u16,
    pub enc_height: u16,
    pub fps: u8,
    pub bitrate_kbps: u32,
    pub screen_width: u16,
    pub screen_height: u16,
    pub capture_width: u16,
    pub capture_height: u16,
    pub color_space: ColorSpace,
    pub monitor_bounds: MonitorBounds,
    pub monitor_index: usize,
    pub monitor_count: usize,
    pub max_width: u16,
    pub codec_backend: CodecBackendPreference,
    pub negotiated_codec: VideoCodecKind,
    pub negotiated_video_caps: u32,
    pub gop_stream_enabled: bool,
    pub max_fps: u8,
}


struct DynamicStreamSettings {
    bitrate_kbps: u32,
    fps: u8,
    monitor_index: usize,
    max_width: usize,
    viewport_logical: (u16, u16),
    viewport_scale_x100: u16,
    request_host_mode_match: bool,
    reconfigure_encoder: bool,
    switch_monitor: bool,
    update_max_width: bool,
    update_host_mode: bool,
    restore_host_mode: bool,
    pending_virtual_display: Option<Option<VirtualDisplaySpec>>,
}

impl DynamicStreamSettings {
    fn request_virtual_display(&mut self, spec: Option<VirtualDisplaySpec>) {
        self.pending_virtual_display = Some(spec);
    }
    fn apply_abr_decision(&mut self, bitrate_kbps: u32, fps: u8) {
        self.bitrate_kbps = bitrate_kbps;
        self.fps = fps;
        self.reconfigure_encoder = true;
    }

    fn request_monitor_switch(&mut self, monitor_index: usize) {
        self.monitor_index = monitor_index;
        self.switch_monitor = true;
    }

    fn apply_max_width(&mut self, max_width: usize) {
        let clamped = max_width.clamp(640, 3840);
        if self.max_width != clamped {
            self.max_width = clamped;
            self.update_max_width = true;
        }
    }

    fn apply_viewport(
        &mut self,
        logical_width: u16,
        logical_height: u16,
        scale_factor_x100: u16,
        encode_max_width: u16,
        request_host_mode_match: bool,
    ) {
        if encode_max_width > 0 {
            self.apply_max_width(encode_max_width as usize);
        }
        if logical_width > 0 && logical_height > 0 {
            self.viewport_logical = (logical_width, logical_height);
            self.viewport_scale_x100 = scale_factor_x100.clamp(50, 500);
            self.request_host_mode_match = request_host_mode_match;
            self.update_host_mode = true;
        }
    }

    fn request_restore_host_mode(&mut self) {
        self.request_host_mode_match = false;
        self.update_host_mode = false;
        self.restore_host_mode = true;
    }
}

/// 解析初始显示器索引、帧率与初始码率。
pub(crate) fn resolve_initial_stream_params(
    params: &VideoPipelineParams,
    monitor_count: usize,
    max_fps: u8,
) -> (usize, u8, u32) {
    let fps = params.fps.clamp(5, max_fps.clamp(5, 120));
    let init_bitrate = if params.bitrate_kbps > 0 {
        params.bitrate_kbps
    } else {
        params.default_bitrate_kbps
    };
    let requested_monitor = if params.monitor_index > 0 {
        params.monitor_index
    } else {
        params.default_monitor
    };
    let mon_idx = if monitor_count > 0 {
        requested_monitor % monitor_count
    } else {
        0
    };
    (mon_idx, fps, init_bitrate)
}

/// 连续采图失败达到阈值自动重建 `ScreenCapturer`（兼容 Windows UAC/锁屏与 macOS 休眠唤醒）。
const CAPTURE_RECREATE_THRESHOLD: u32 = 5;
/// 周期性检测显示器分辨率 / DPI / 虚拟桌面原点变化的轮询间隔。
const MONITOR_BOUNDS_POLL_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) fn should_recreate_capturer(error_streak: u32) -> bool {
    error_streak > 0 && error_streak.is_multiple_of(CAPTURE_RECREATE_THRESHOLD)
}

/// 采图连续失败时的退避间隔：从 50ms 指数退避至 1500ms，避免锁屏/息屏期间空转耗 CPU。
pub(crate) fn compute_capture_error_backoff(error_streak: u32) -> Duration {
    let shift = error_streak.saturating_sub(1).min(5);
    let ms = 50u64.saturating_mul(1u64 << shift).min(1500);
    Duration::from_millis(ms)
}

fn emit_stream_info(
    ctrl_tx: &tokio_mpsc::Sender<ControlMessage>,
    input_tx: &Option<mpsc::SyncSender<InputCommand>>,
    capturer: &ScreenCapturer,
    capture_dims: Option<(u16, u16)>,
    encoder_backend: &AtomicU8,
    stream_meta: (usize, u8, u32, u8),
) {
    let (max_width, fps, video_caps, codec_id) = stream_meta;
    let (sw, sh) = capturer.screen_dimensions();
    let (cap_w, cap_h) = capture_dims.unwrap_or_else(|| capturer.physical_dimensions());
    let (ew, eh) = compute_target_dims(cap_w as usize, cap_h as usize, max_width);
    if let Some(tx) = input_tx {
        let _ = tx.try_send(InputCommand::UpdateBounds(capturer.monitor_bounds()));
    }
    let available_modes = list_usable_display_modes(capturer.monitor_bounds())
        .into_iter()
        .map(|m| RemoteDisplayModeInfo {
            width: m.logical_width.min(u16::MAX as u32) as u16,
            height: m.logical_height.min(u16::MAX as u32) as u16,
            refresh_hz: (m.refresh_hz_x100 / 100).min(u16::MAX as u32) as u16,
            hidpi: m.is_hidpi,
        })
        .collect();
    let backend_str = CodecBackendKind::from_u8(encoder_backend.load(Ordering::Relaxed))
        .as_str()
        .to_string();
    let _ = ctrl_tx.try_send(ControlMessage::StreamInfo {
        width: ew as u16,
        height: eh as u16,
        fps,
        codec: VideoCodecKind::from_wire_id(codec_id).as_str().to_string(),
        screen_width: sw,
        screen_height: sh,
        capture_width: cap_w,
        capture_height: cap_h,
        monitor_index: capturer.monitor_index(),
        monitor_count: capturer.monitor_count(),
        host_os: PlatformOs::current(),
        input_protocol_version: INPUT_PROTOCOL_V2_SCANCODE,
        display_protocol_version: DISPLAY_PROTOCOL_V2_HOST_MODE,
        available_modes,
        encoder_backend: backend_str,
        video_caps,
    });
}

/// 根据目标帧率与连续静止帧计数计算采图间隔：
/// - 静止超过 1 秒后平滑降频至 ≤6.6 FPS（150ms）；
/// - 持续深度静止后进一步降频至 ≤3.3 FPS（300ms），压低空闲软采 CPU 与功耗。
pub(crate) fn compute_capture_interval(cur_fps: u8, static_streak: u32) -> Duration {
    let base_interval = Duration::from_secs_f64(1.0 / cur_fps.max(1) as f64);
    let fps = cur_fps.max(1) as u32;
    if static_streak > fps.saturating_mul(3) {
        base_interval.max(Duration::from_millis(300))
    } else if static_streak > fps {
        base_interval.max(Duration::from_millis(150))
    } else {
        base_interval
    }
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// 被控端实时视频采图、H.264 编码、ABR 自适应调节与 QUIC 单向流发送管线。
/// 持有生命周期句柄；`Drop` 时自动置位停止标志以终止采图线程与发送任务。
pub struct VideoPipeline {
    stop_flag: Arc<AtomicBool>, force_idr: Arc<AtomicBool>, wake_requested: Arc<AtomicBool>, chroma_mode: Arc<AtomicU8>,
    capture_wake: Arc<CaptureWakeSignal>, abr: AdaptiveController, settings: Arc<Mutex<DynamicStreamSettings>>, capture_dims: Arc<Mutex<(u16, u16)>>,
}

impl VideoPipeline {
    /// 枚举本机显示器并计算初始编码尺寸与推流参数。
    pub fn probe_initial_layout(params: &VideoPipelineParams) -> Result<InitialStreamLayout> {
        let monitors = ScreenCapturer::list_monitors()?;
        if monitors.is_empty() {
            bail!("no monitors detected on host");
        }
        let monitor_count = monitors.len();
        let host_caps = detect_preferred_backend_for(params.codec_backend).to_video_caps_mask()
            | detect_virtual_display_capabilities().to_video_caps_mask()
            | VIDEO_CAP_CURSOR_LAYER | VIDEO_CAP_CHROMA_444 | VIDEO_CAP_CLIPBOARD_IMAGE;
        let init_br_req = if params.bitrate_kbps > 0 {
            params.bitrate_kbps
        } else {
            params.default_bitrate_kbps
        };
        let neg = negotiate_video_stream(params.client_video_caps, host_caps, params.fps, init_br_req);
        let max_fps = if neg.high_fps_enabled {
            meshdesk_proto::MAX_VIDEO_FPS
        } else {
            meshdesk_proto::DEFAULT_VIDEO_FPS
        };
        let (monitor_index, fps, raw_bitrate_kbps) =
            resolve_initial_stream_params(params, monitor_count, max_fps);
        let monitor_bounds = monitors[monitor_index].bounds();
        let screen_width = monitor_bounds.width;
        let screen_height = monitor_bounds.height;
        let (capture_width, capture_height) = monitors[monitor_index].physical_dimensions();
        let (enc_w, enc_h) = compute_target_dims(
            capture_width as usize,
            capture_height as usize,
            params.max_width as usize,
        );
        let bitrate_kbps = if raw_bitrate_kbps >= 4000 {
            recommended_bitrate_kbps(enc_w, enc_h, fps, true).max(raw_bitrate_kbps.min(50_000))
        } else {
            raw_bitrate_kbps
        };
        let color_space = if params.color_bt709_full {
            ColorSpace::Bt709Full
        } else {
            ColorSpace::Bt601Studio
        };
        Ok(InitialStreamLayout {
            enc_width: enc_w as u16,
            enc_height: enc_h as u16,
            fps,
            bitrate_kbps,
            screen_width,
            screen_height,
            capture_width,
            capture_height,
            color_space,
            monitor_bounds,
            monitor_index,
            monitor_count,
            max_width: params.max_width,
            codec_backend: params.codec_backend,
            negotiated_codec: neg.codec,
            negotiated_video_caps: neg.negotiated_caps,
            gop_stream_enabled: neg.gop_stream_enabled,
            max_fps,
        })
    }

    /// 启动后台采图编码线程与 QUIC 单向流发送任务。
    pub fn start(
        layout: InitialStreamLayout,
        connection: Connection,
        ctrl_tx: tokio_mpsc::Sender<ControlMessage>,
        input_tx: Option<mpsc::SyncSender<InputCommand>>,
        capture_wake: Arc<CaptureWakeSignal>,
        exit_signal: PipelineExitSignal,
    ) -> Self {
        let (stop_flag, force_idr, wake_requested) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let chroma_mode = Arc::new(AtomicU8::new(ChromaMode::AutoSmart.to_wire_u8()));
        let active_max_width = Arc::new(AtomicUsize::new(layout.max_width as usize));
        let capture_dims = Arc::new(Mutex::new((layout.capture_width, layout.capture_height)));
        let settings = Arc::new(Mutex::new(DynamicStreamSettings {
            bitrate_kbps: layout.bitrate_kbps, fps: layout.fps, monitor_index: layout.monitor_index, max_width: layout.max_width as usize,
            viewport_logical: (0, 0), viewport_scale_x100: 100, request_host_mode_match: false, reconfigure_encoder: false,
            switch_monitor: false, update_max_width: false, update_host_mode: false, restore_host_mode: false, pending_virtual_display: None,
        }));
        let abr = AdaptiveController::new(layout.bitrate_kbps, layout.fps);
        let captured_slot = FreshnessSlot::<CapturedFrame>::shared();
        let outgoing_slot = FreshnessSlot::<OutgoingVideoFrame>::shared();
        let outgoing_notify = Arc::new(Notify::new());
        let cur_fps_shared = Arc::new(AtomicU8::new(layout.fps));
        let static_streak_shared = Arc::new(AtomicU32::new(0));
        let active_encoder_backend = Arc::new(AtomicU8::new(CodecBackendKind::OpenH264Software.to_u8()));
        let active_video_codec = Arc::new(AtomicU8::new(layout.negotiated_codec.wire_id()));

        // 1) 独立采图线程：与视频编码流水线重叠执行，通过容量=1 的 captured_slot 丢旧保新
        let cap_stop = Arc::clone(&stop_flag);
        let cap_idr = Arc::clone(&force_idr);
        let cap_wake = Arc::clone(&wake_requested);
        let cap_out = Arc::clone(&captured_slot);
        let cap_settings = Arc::clone(&settings);
        let cap_dims_shared = Arc::clone(&capture_dims);
        let cap_ctrl_tx = ctrl_tx.clone();
        let cap_input_tx = input_tx;
        let cap_max_w = Arc::clone(&active_max_width);
        let cap_fps = Arc::clone(&cur_fps_shared);
        let cap_static = Arc::clone(&static_streak_shared);
        let cap_enc_backend = Arc::clone(&active_encoder_backend);
        let cap_codec = Arc::clone(&active_video_codec);
        let cap_wake_sig = Arc::clone(&capture_wake);
        let cap_exit_sig = exit_signal.clone();

        std::thread::Builder::new()
            .name("meshdesk-capture".to_string())
            .spawn(move || {
                let _panic_guard = PanicExitGuard::new(
                    Arc::clone(&cap_stop),
                    cap_exit_sig.clone(),
                    "被控端屏幕采集线程",
                );
                let _awake_guard = DisplayAwakeGuard::acquire();
                let data_dir = default_data_dir();
                let _ = recover_stale_virtual_display(&data_dir);
                let mut display_guard = DisplayModeGuard::new(data_dir.clone());
                let mut virtual_display_guard = VirtualDisplayGuard::new(data_dir);
                let _ = attach_thread_to_active_input_desktop();
                wake_display_now();

                let mut capturer = match ScreenCapturer::by_index(layout.monitor_index) {
                    Ok(c) => c,
                    Err(err) => {
                        let reason = format!("被控端屏幕采集启动失败：{err}");
                        error!(%err, "failed to initialize screen capturer");
                        let _ = cap_ctrl_tx.try_send(ControlMessage::AuthFailed {
                            reason: reason.clone(),
                        });
                        cap_stop.store(true, Ordering::Relaxed);
                        cap_exit_sig.notify_fatal(reason);
                        return;
                    }
                };

                info!(monitor = layout.monitor_index, backend = capturer.backend_name(), "initialized host screen capturer");
                let mut cur_mon = layout.monitor_index;
                let mut cur_bounds = capturer.monitor_bounds();
                let mut last_bounds_poll = Instant::now();
                let mut last_frame_dims: Option<(usize, usize)> = None;
                let mut reported_host_state = HostDesktopState::Active;
                let mut capture_error_streak: u32 = 0;
                let cursor_layer_enabled = (layout.negotiated_video_caps & VIDEO_CAP_CURSOR_LAYER) != 0;
                let mut cursor_filter = CursorChangeFilter::default();

                while !cap_stop.load(Ordering::Relaxed) {
                    let tick = Instant::now();
                    let wake_seq = cap_wake_sig.snapshot();
                    let cur_fps = cap_fps.load(Ordering::Relaxed).max(5);

                    if cap_wake.swap(false, Ordering::Relaxed) {
                        wake_display_now();
                        match ScreenCapturer::by_index(cur_mon) {
                            Ok(new_cap) => {
                                cur_mon = new_cap.monitor_index();
                                cur_bounds = new_cap.monitor_bounds();
                                last_frame_dims = None;
                                capture_error_streak = 0;
                                if let Ok(mut d) = cap_dims_shared.lock() {
                                    *d = new_cap.physical_dimensions();
                                }
                                emit_stream_info(
                                    &cap_ctrl_tx,
                                    &cap_input_tx,
                                    &new_cap,
                                    None,
                                    &cap_enc_backend,
                                    (cap_max_w.load(Ordering::Relaxed), cur_fps, layout.negotiated_video_caps, cap_codec.load(Ordering::Relaxed)),
                                );
                                capturer = new_cap;
                                info!(monitor = cur_mon, bounds = ?cur_bounds, "host wake refreshed capturer");
                            }
                            Err(err) => warn!(%err, "host wake failed to refresh capturer"),
                        }
                        cap_idr.store(true, Ordering::Relaxed);
                    }

                    let (do_switch, do_host_mode, do_restore_host_mode, vdd_req, target_mon, vp_logical, vp_scale_x100, req_host_mode) = {
                        let mut guard = cap_settings.lock().unwrap_or_else(|e| e.into_inner());
                        let sw = guard.switch_monitor;
                        let uhm = guard.update_host_mode;
                        let rhm = guard.restore_host_mode;
                        let vdd = guard.pending_virtual_display.take();
                        guard.switch_monitor = false;
                        guard.update_host_mode = false;
                        guard.restore_host_mode = false;
                        (sw, uhm, rhm, vdd, guard.monitor_index, guard.viewport_logical, guard.viewport_scale_x100, guard.request_host_mode_match)
                    };

                    if let Some(maybe_spec) = vdd_req {
                        let rebound = match maybe_spec {
                            Some(spec) => match virtual_display_guard.activate(spec) {
                                Ok(VirtualDisplayOutcome::Activated { bounds, .. }) => ScreenCapturer::by_matching_bounds(bounds).ok(),
                                Ok(VirtualDisplayOutcome::Unavailable { reason }) => {
                                    warn!(%reason, "4K virtual display unavailable; staying on physical display");
                                    None
                                }
                                Ok(VirtualDisplayOutcome::Deactivated) => None,
                                Err(err) => { warn!(%err, "failed to activate 4K virtual display"); None }
                            },
                            None => if virtual_display_guard.deactivate() {
                                std::thread::sleep(Duration::from_millis(200));
                                ScreenCapturer::primary().ok()
                            } else { None },
                        };
                        if let Some(new_cap) = rebound {
                            cur_mon = new_cap.monitor_index();
                            cur_bounds = new_cap.monitor_bounds();
                            last_frame_dims = None;
                            capture_error_streak = 0;
                            if let Ok(mut d) = cap_dims_shared.lock() { *d = new_cap.physical_dimensions(); }
                            emit_stream_info(&cap_ctrl_tx, &cap_input_tx, &new_cap, None, &cap_enc_backend, (cap_max_w.load(Ordering::Relaxed), cur_fps, layout.negotiated_video_caps, cap_codec.load(Ordering::Relaxed)));
                            capturer = new_cap;
                            cap_idr.store(true, Ordering::Relaxed);
                        }
                    }

                    if do_switch {
                        if virtual_display_guard.deactivate() || display_guard.restore_now() {
                            std::thread::sleep(Duration::from_millis(120));
                        }
                        match ScreenCapturer::by_index(target_mon) {
                            Ok(new_cap) => {
                                let (sw, sh) = new_cap.screen_dimensions();
                                let (cw, ch) = new_cap.physical_dimensions();
                                let mw = cap_max_w.load(Ordering::Relaxed);
                                let (ew, eh) = compute_target_dims(cw as usize, ch as usize, mw);
                                info!(monitor = new_cap.monitor_index(), sw, sh, cw, ch, ew, eh, "switched active monitor");
                                if let Ok(mut d) = cap_dims_shared.lock() { *d = (cw, ch); }
                                emit_stream_info(&cap_ctrl_tx, &cap_input_tx, &new_cap, Some((cw, ch)), &cap_enc_backend, (mw, cur_fps, layout.negotiated_video_caps, cap_codec.load(Ordering::Relaxed)));
                                cur_mon = new_cap.monitor_index();
                                cur_bounds = new_cap.monitor_bounds();
                                last_frame_dims = None;
                                capturer = new_cap;
                                capture_error_streak = 0;
                                cap_idr.store(true, Ordering::Relaxed);
                            }
                            Err(err) => warn!(%err, "failed to switch monitor"),
                        }
                    }

                    if do_restore_host_mode && (virtual_display_guard.deactivate() || display_guard.restore_now()) {
                        std::thread::sleep(Duration::from_millis(150));
                        if let Ok(new_cap) = ScreenCapturer::primary().or_else(|_| ScreenCapturer::by_index(cur_mon)) {
                            cur_mon = new_cap.monitor_index();
                            cur_bounds = new_cap.monitor_bounds();
                            last_frame_dims = None;
                            capture_error_streak = 0;
                            if let Ok(mut d) = cap_dims_shared.lock() { *d = new_cap.physical_dimensions(); }
                            emit_stream_info(&cap_ctrl_tx, &cap_input_tx, &new_cap, None, &cap_enc_backend, (cap_max_w.load(Ordering::Relaxed), cur_fps, layout.negotiated_video_caps, cap_codec.load(Ordering::Relaxed)));
                            capturer = new_cap;
                            cap_idr.store(true, Ordering::Relaxed);
                        }
                    }

                    if do_host_mode {
                        let mode_changed = if req_host_mode {
                            match display_guard.match_to_viewport(
                                cur_bounds,
                                vp_logical.0 as u32,
                                vp_logical.1 as u32,
                                vp_scale_x100,
                            ) {
                                Ok(ModeSwitchOutcome::Switched(_)) => true,
                                Ok(
                                    ModeSwitchOutcome::Unchanged
                                    | ModeSwitchOutcome::FallbackEncodeOnly,
                                ) => false,
                                Err(err) => {
                                    warn!(%err, "host display mode match failed; falling back to encode-only");
                                    false
                                }
                            }
                        } else {
                            display_guard.restore_now()
                        };
                        if mode_changed {
                            std::thread::sleep(Duration::from_millis(120));
                            if let Ok(new_cap) = ScreenCapturer::by_index(cur_mon) {
                                cur_mon = new_cap.monitor_index();
                                cur_bounds = new_cap.monitor_bounds();
                                last_frame_dims = None;
                                capture_error_streak = 0;
                                if let Ok(mut d) = cap_dims_shared.lock() {
                                    *d = new_cap.physical_dimensions();
                                }
                                emit_stream_info(
                                    &cap_ctrl_tx,
                                    &cap_input_tx,
                                    &new_cap,
                                    None,
                                    &cap_enc_backend,
                                    (cap_max_w.load(Ordering::Relaxed), cur_fps, layout.negotiated_video_caps, cap_codec.load(Ordering::Relaxed)),
                                );
                                capturer = new_cap;
                                cap_idr.store(true, Ordering::Relaxed);
                            }
                        }
                    }

                    if last_bounds_poll.elapsed() >= MONITOR_BOUNDS_POLL_INTERVAL {
                        last_bounds_poll = Instant::now();
                        let _ = attach_thread_to_active_input_desktop();
                        if let Ok(monitors) = ScreenCapturer::list_monitors()
                            && !monitors.is_empty()
                        {
                            let safe_idx = cur_mon % monitors.len();
                            let latest_bounds = monitors[safe_idx].bounds();
                            if latest_bounds != cur_bounds
                                || monitors.len() != capturer.monitor_count()
                            {
                                info!(
                                    old = ?cur_bounds,
                                    new = ?latest_bounds,
                                    "detected runtime monitor bounds/DPI change; refreshing capturer"
                                );
                                if let Ok(new_cap) = ScreenCapturer::by_index(safe_idx) {
                                    cur_mon = new_cap.monitor_index();
                                    cur_bounds = new_cap.monitor_bounds();
                                    last_frame_dims = None;
                                    if let Ok(mut d) = cap_dims_shared.lock() {
                                        *d = new_cap.physical_dimensions();
                                    }
                                    emit_stream_info(
                                        &cap_ctrl_tx,
                                        &cap_input_tx,
                                        &new_cap,
                                        None,
                                        &cap_enc_backend,
                                        (cap_max_w.load(Ordering::Relaxed), cur_fps, layout.negotiated_video_caps, cap_codec.load(Ordering::Relaxed)),
                                    );
                                    capturer = new_cap;
                                    cap_idr.store(true, Ordering::Relaxed);
                                }
                            }
                        }
                    }

                    let target_interval = compute_capture_interval(cur_fps, cap_static.load(Ordering::Relaxed));
                    let mut event_waited = false;
                    match capturer.capture_next(target_interval.as_millis().clamp(1, 100) as u32) {
                        Ok(CaptureOutcome::Frame(f)) => {
                            capture_error_streak = 0;
                            if reported_host_state != HostDesktopState::Active {
                                reported_host_state = HostDesktopState::Active;
                                let _ = cap_ctrl_tx.try_send(ControlMessage::HostStatus {
                                    state: HostDesktopState::Active,
                                    message: "被控端桌面已恢复".to_string(),
                                });
                                last_bounds_poll = Instant::now() - MONITOR_BOUNDS_POLL_INTERVAL;
                                cap_idr.store(true, Ordering::Relaxed);
                            }
                            let dims = (f.width, f.height);
                            let cap_u16 = (
                                f.width.min(u16::MAX as usize) as u16,
                                f.height.min(u16::MAX as usize) as u16,
                            );
                            if last_frame_dims.is_none() {
                                debug!(
                                    width = f.width,
                                    height = f.height,
                                    monitor = cur_mon,
                                    "hop1: captured first screen frame"
                                );
                                let prev_reported = cap_dims_shared.lock().ok().map(|d| *d);
                                if prev_reported != Some(cap_u16) {
                                    if let Ok(mut d) = cap_dims_shared.lock() {
                                        *d = cap_u16;
                                    }
                                    emit_stream_info(
                                        &cap_ctrl_tx,
                                        &cap_input_tx,
                                        &capturer,
                                        Some(cap_u16),
                                        &cap_enc_backend,
                                        (cap_max_w.load(Ordering::Relaxed), cur_fps, layout.negotiated_video_caps, cap_codec.load(Ordering::Relaxed)),
                                    );
                                }
                            } else if last_frame_dims.is_some_and(|prev| prev != dims) {
                                info!(
                                    old = ?last_frame_dims,
                                    new = ?dims,
                                    "captured frame dimensions changed; refreshing bounds and IDR"
                                );
                                if let Ok(mut d) = cap_dims_shared.lock() {
                                    *d = cap_u16;
                                }
                                if let Ok(new_cap) = ScreenCapturer::by_index(cur_mon) {
                                    cur_mon = new_cap.monitor_index();
                                    cur_bounds = new_cap.monitor_bounds();
                                    emit_stream_info(
                                        &cap_ctrl_tx,
                                        &cap_input_tx,
                                        &new_cap,
                                        Some(cap_u16),
                                        &cap_enc_backend,
                                        (cap_max_w.load(Ordering::Relaxed), cur_fps, layout.negotiated_video_caps, cap_codec.load(Ordering::Relaxed)),
                                    );
                                    capturer = new_cap;
                                }
                                cap_idr.store(true, Ordering::Relaxed);
                            }
                            last_frame_dims = Some(dims);
                            cap_out.push(f);
                            if cursor_layer_enabled && let Some(c) = capture_host_cursor(cur_bounds).and_then(|s| cursor_filter.filter(s)) {
                                let _ = cap_ctrl_tx.try_send(ControlMessage::CursorUpdate { x_norm: c.x_norm, y_norm: c.y_norm, visible: c.visible, shape: c.shape });
                            }
                        }
                        Ok(CaptureOutcome::Unchanged) => {
                            capture_error_streak = 0; cap_static.fetch_add(1, Ordering::Relaxed); event_waited = capturer.is_event_driven_wait();
                            if cursor_layer_enabled && let Some(c) = capture_host_cursor(cur_bounds).and_then(|s| cursor_filter.filter(s)) {
                                let _ = cap_ctrl_tx.try_send(ControlMessage::CursorUpdate { x_norm: c.x_norm, y_norm: c.y_norm, visible: c.visible, shape: c.shape });
                            }
                        }
                        Err(err) => {
                            capture_error_streak = capture_error_streak.saturating_add(1);
                            warn!(%err, streak = capture_error_streak, "screen capture error");
                            let next_state = if !is_input_desktop_accessible() {
                                HostDesktopState::LockedOrSecureDesktop
                            } else if capture_error_streak >= CAPTURE_RECREATE_THRESHOLD {
                                HostDesktopState::CaptureUnavailable
                            } else {
                                reported_host_state
                            };
                            if next_state != reported_host_state {
                                reported_host_state = next_state;
                                let message = match next_state {
                                    HostDesktopState::LockedOrSecureDesktop => {
                                        "被控端已锁屏或处于安全桌面，解锁后将自动恢复".to_string()
                                    }
                                    HostDesktopState::CaptureUnavailable => {
                                        "被控端屏幕采集暂时中断，正在自动恢复...".to_string()
                                    }
                                    HostDesktopState::Active => String::new(),
                                };
                                let _ = cap_ctrl_tx.try_send(ControlMessage::HostStatus {
                                    state: next_state,
                                    message,
                                });
                            }
                            if should_recreate_capturer(capture_error_streak) {
                                let _ = attach_thread_to_active_input_desktop();
                                warn!(monitor = cur_mon, "recreating screen capturer after consecutive errors");
                                match ScreenCapturer::by_index(cur_mon) {
                                    Ok(new_cap) => {
                                        let (sw, sh) = new_cap.screen_dimensions();
                                        if let Ok(mut d) = cap_dims_shared.lock() {
                                            *d = new_cap.physical_dimensions();
                                        }
                                        emit_stream_info(
                                            &cap_ctrl_tx,
                                            &cap_input_tx,
                                            &new_cap,
                                            None,
                                            &cap_enc_backend,
                                            (cap_max_w.load(Ordering::Relaxed), cur_fps, layout.negotiated_video_caps, cap_codec.load(Ordering::Relaxed)),
                                        );
                                        cur_mon = new_cap.monitor_index();
                                        cur_bounds = new_cap.monitor_bounds();
                                        last_frame_dims = None;
                                        capturer = new_cap;
                                        capture_error_streak = 0;
                                        cap_idr.store(true, Ordering::Relaxed);
                                        info!(monitor = cur_mon, sw, sh, "screen capturer recreated successfully");
                                    }
                                    Err(re_err) => {
                                        warn!(%re_err, "failed to recreate screen capturer");
                                    }
                                }
                            }
                            std::thread::sleep(compute_capture_error_backoff(capture_error_streak));
                            continue;
                        }
                    }

                    let elapsed = tick.elapsed();
                    if !event_waited && elapsed < target_interval && cap_wake_sig.wait_for(wake_seq, target_interval - elapsed) { cap_static.store(0, Ordering::Relaxed); }
                }
                info!(dropped = cap_out.dropped_count(), "capture loop stopped");
            })
            .ok();

        // 2) 独立 H.264 编码线程：从 captured_slot 消费最新采图帧并通过 Notify 零阻塞唤醒发送协程
        let enc_stop = Arc::clone(&stop_flag);
        let enc_idr = Arc::clone(&force_idr);
        let enc_in = Arc::clone(&captured_slot);
        let enc_out = Arc::clone(&outgoing_slot);
        let enc_notify = Arc::clone(&outgoing_notify);
        let enc_settings = Arc::clone(&settings);
        let enc_ctrl_tx = ctrl_tx;
        let enc_max_w = Arc::clone(&active_max_width);
        let enc_fps = Arc::clone(&cur_fps_shared);
        let enc_static = Arc::clone(&static_streak_shared);
        let enc_backend_shared = Arc::clone(&active_encoder_backend);
        let enc_codec_shared = Arc::clone(&active_video_codec);
        let enc_chroma = Arc::clone(&chroma_mode);
        let enc_exit_sig = exit_signal.clone();

        std::thread::Builder::new()
            .name("meshdesk-encode".to_string())
            .spawn(move || {
                let _panic_guard = PanicExitGuard::new(Arc::clone(&enc_stop), enc_exit_sig.clone(), "被控端视频编码线程");
                let available_modes: Vec<RemoteDisplayModeInfo> = list_usable_display_modes(layout.monitor_bounds)
                    .into_iter()
                    .map(|m| RemoteDisplayModeInfo {
                        width: m.logical_width.min(u16::MAX as u32) as u16,
                        height: m.logical_height.min(u16::MAX as u32) as u16,
                        refresh_hz: (m.refresh_hz_x100 / 100).min(u16::MAX as u32) as u16,
                        hidpi: m.is_hidpi,
                    })
                    .collect();
                let send_enc_info = |w: u16, h: u16, fps: u8, backend: CodecBackendKind, codec: VideoCodecKind| {
                    let _ = enc_ctrl_tx.try_send(ControlMessage::StreamInfo {
                        width: w, height: h, fps, codec: codec.as_str().to_string(),
                        screen_width: layout.screen_width, screen_height: layout.screen_height,
                        capture_width: layout.capture_width, capture_height: layout.capture_height,
                        monitor_index: layout.monitor_index, monitor_count: layout.monitor_count,
                        host_os: PlatformOs::current(),
                        input_protocol_version: INPUT_PROTOCOL_V2_SCANCODE,
                        display_protocol_version: DISPLAY_PROTOCOL_V2_HOST_MODE,
                        available_modes: available_modes.clone(),
                        encoder_backend: backend.as_str().to_string(),
                        video_caps: layout.negotiated_video_caps,
                    });
                };
                let mut encoder = match create_video_encoder_for_codec(
                    layout.max_width as usize, layout.bitrate_kbps, layout.fps, layout.color_space, layout.codec_backend, layout.negotiated_codec,
                ) {
                    Ok(e) => {
                        let kind = e.backend_kind();
                        let codec = e.codec_kind();
                        enc_backend_shared.store(kind.to_u8(), Ordering::Relaxed);
                        enc_codec_shared.store(codec.wire_id(), Ordering::Relaxed);
                        info!(backend = kind.as_str(), codec = codec.as_str(), "initialized host video encoder backend");
                        send_enc_info(layout.enc_width, layout.enc_height, layout.fps, kind, codec);
                        e
                    }
                    Err(err) => {
                        let reason = format!("被控端视频编码器初始化失败：{err}");
                        error!(%err, "failed to create video encoder");
                        let _ = enc_ctrl_tx.try_send(ControlMessage::AuthFailed { reason: reason.clone() });
                        enc_stop.store(true, Ordering::Relaxed);
                        enc_exit_sig.notify_fatal(reason);
                        return;
                    }
                };
                let color_flag = if layout.color_space == ColorSpace::Bt709Full { FLAG_COLOR_BT709_FULL } else { 0 };
                let mut frame_id = 1u64;
                let mut static_streak: u32 = 0;
                let mut encode_error_streak: u32 = 0;
                let mut dirty_tracker = DirtyTileTracker::new();
                let chroma_444_ok = (layout.negotiated_video_caps & VIDEO_CAP_CHROMA_444) != 0;
                let mut sharpen_sched = StaticSharpenScheduler::new(DEFAULT_STATIC_SHARPEN_DELAY);
                let mut i444_buf = Vec::new(); let mut last_captured: Option<CapturedFrame> = None;
                let mut last_reported_backend = encoder.backend_kind();
                let mut last_reported_codec = encoder.codec_kind();
                let mut live_bitrate_kbps = layout.bitrate_kbps;
                let mut emit_i444 = |cap: &CapturedFrame, fid: &mut u64, br_kbps: u32| -> bool {
                    let budget = compute_sharpen_byte_budget(br_kbps);
                    let Some((sw, sh, data)) = encode_i444_sharpen_rgba(&cap.rgba, cap.width, cap.height, enc_max_w.load(Ordering::Relaxed), layout.color_space, budget, &mut i444_buf) else { return false; };
                    let header = VideoFrameHeader { frame_id: *fid, pts_us: now_us(), width: sw, height: sh, codec: CODEC_I444_SHARPEN, flags: FLAG_KEYFRAME | color_flag, payload_len: data.len() as u32 };
                    if enc_out.push_and_report_drop(OutgoingVideoFrame { header, payload: data.into() }) { enc_idr.store(true, Ordering::Relaxed); }
                    enc_notify.notify_one(); *fid += 1; true
                };

                while !enc_stop.load(Ordering::Relaxed) {
                    let (do_reconf, do_max_w, target_br, target_fps, target_max_w) = {
                        let mut guard = enc_settings.lock().unwrap_or_else(|e| e.into_inner());
                        let reconf = guard.reconfigure_encoder;
                        let umw = guard.update_max_width;
                        guard.reconfigure_encoder = false;
                        guard.update_max_width = false;
                        (reconf, umw, guard.bitrate_kbps, guard.fps, guard.max_width)
                    };
                    if do_max_w {
                        enc_max_w.store(target_max_w, Ordering::Relaxed);
                        if encoder.set_max_width(target_max_w) {
                            info!(max_width = target_max_w, "dynamic viewport updated encode max_width");
                        }
                    }
                    if do_reconf {
                        if let Err(err) = encoder.reconfigure(target_br, target_fps) {
                            warn!(%err, "failed to reconfigure video encoder");
                        } else {
                            live_bitrate_kbps = target_br;
                            let clamped_fps = target_fps.clamp(5, layout.max_fps);
                            enc_fps.store(clamped_fps, Ordering::Relaxed);
                            info!(bitrate_kbps = target_br, fps = clamped_fps, "ABR updated encoder settings");
                        }
                    }

                    let Some(captured) = enc_in.wait_take_timeout(Duration::from_millis(120)) else {
                        let now = Instant::now(); sharpen_sched.set_mode(ChromaMode::from_wire_u8(enc_chroma.load(Ordering::Relaxed)), now);
                        if chroma_444_ok && sharpen_sched.should_sharpen_still(now) && let Some(ref last) = last_captured { let _ = emit_i444(last, &mut frame_id, live_bitrate_kbps); }
                        continue;
                    };
                    let captured = last_captured.insert(captured);
                    let now = Instant::now();
                    sharpen_sched.set_mode(ChromaMode::from_wire_u8(enc_chroma.load(Ordering::Relaxed)), now);
                    let need_idr = enc_idr.swap(false, Ordering::Relaxed);
                    let dirty = dirty_tracker.inspect_rgba(&captured.rgba, captured.width, captured.height);
                    let is_motion = need_idr || !dirty.is_static();
                    if is_motion && chroma_444_ok && sharpen_sched.on_motion_frame(now) && emit_i444(captured, &mut frame_id, live_bitrate_kbps) {
                        sharpen_sched.mark_sharpened(); static_streak = 0; enc_static.store(0, Ordering::Relaxed); continue;
                    }
                    let enc_res = if !is_motion {
                        Ok(None)
                    } else {
                        encoder.encode_rgba_if_changed(&captured.rgba, captured.width, captured.height, need_idr)
                    };
                    match enc_res {
                        Ok(Some(pkt)) if !pkt.data.is_empty() => {
                            encode_error_streak = 0;
                            static_streak = 0;
                            enc_static.store(0, Ordering::Relaxed);
                            let (cur_backend, cur_codec) = (encoder.backend_kind(), encoder.codec_kind());
                            if cur_backend != last_reported_backend || cur_codec != last_reported_codec {
                                last_reported_backend = cur_backend;
                                last_reported_codec = cur_codec;
                                enc_backend_shared.store(cur_backend.to_u8(), Ordering::Relaxed);
                                enc_codec_shared.store(cur_codec.wire_id(), Ordering::Relaxed);
                                warn!(backend = cur_backend.as_str(), codec = cur_codec.as_str(), "hop2: encoder backend/codec switched at runtime");
                                send_enc_info(pkt.width, pkt.height, enc_fps.load(Ordering::Relaxed), cur_backend, cur_codec);
                            }
                            if frame_id == 1 {
                                debug!(width = pkt.width, height = pkt.height, bytes = pkt.data.len(), keyframe = pkt.keyframe, backend = cur_backend.as_str(), codec = cur_codec.as_str(), "hop2: encoded first video frame");
                            }
                            let flags = (if pkt.keyframe { FLAG_KEYFRAME } else { 0 }) | color_flag;
                            let header = VideoFrameHeader { frame_id, pts_us: now_us(), width: pkt.width, height: pkt.height, codec: cur_codec.wire_id(), flags, payload_len: pkt.data.len() as u32 };
                            if enc_out.push_and_report_drop(OutgoingVideoFrame { header, payload: pkt.data }) { enc_idr.store(true, Ordering::Relaxed); }
                            enc_notify.notify_one();
                            frame_id += 1;
                        }
                        Ok(Some(_)) => { static_streak = 0; enc_static.store(0, Ordering::Relaxed); }
                        Ok(None) => {
                            static_streak = static_streak.saturating_add(1);
                            enc_static.store(static_streak, Ordering::Relaxed);
                            if chroma_444_ok && sharpen_sched.should_sharpen_still(now) && emit_i444(captured, &mut frame_id, live_bitrate_kbps) { continue; }
                            match encoder.encode_still_refinement_if_due(&captured.rgba, captured.width, captured.height, now) {
                                Ok(Some(pkt)) if !pkt.data.is_empty() => {
                                    let flags = (if pkt.keyframe { FLAG_KEYFRAME } else { 0 }) | color_flag;
                                    let header = VideoFrameHeader { frame_id, pts_us: now_us(), width: pkt.width, height: pkt.height, codec: encoder.codec_kind().wire_id(), flags, payload_len: pkt.data.len() as u32 };
                                    if enc_out.push_and_report_drop(OutgoingVideoFrame { header, payload: pkt.data }) { enc_idr.store(true, Ordering::Relaxed); }
                                    enc_notify.notify_one();
                                    frame_id += 1;
                                }
                                Ok(_) => {}
                                Err(err) => warn!(%err, "still-frame refinement encode failed"),
                            }
                        }
                        Err(err) => {
                            encode_error_streak = encode_error_streak.saturating_add(1);
                            warn!(%err, streak = encode_error_streak, "H.264 encode failed");
                            if encode_error_streak >= 5 {
                                let reason = format!("被控端 H.264 编码连续失败：{err}");
                                enc_stop.store(true, Ordering::Relaxed);
                                enc_exit_sig.notify_fatal(reason);
                                break;
                            }
                        }
                    }
                }
                info!(dropped = enc_out.dropped_count(), "encode loop stopped");
            })
            .ok();

        // 3) 纯异步 QUIC 发送任务（tokio::sync::Notify 零 spawn_blocking 唤醒）
        spawn_video_sender_task(
            connection,
            Arc::clone(&stop_flag),
            Arc::clone(&force_idr),
            outgoing_slot,
            outgoing_notify,
            exit_signal,
            layout.gop_stream_enabled,
        );

        Self { stop_flag, force_idr, wake_requested, chroma_mode, capture_wake, abr, settings, capture_dims }
    }

    pub fn on_feedback(&mut self, rtt_ms: f32, decoded_fps: u8, dropped_frames: u64, direct: bool) {
        let decision = self
            .abr
            .on_feedback(rtt_ms, decoded_fps, dropped_frames, direct);
        if decision.should_reconfigure {
            let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
            guard.apply_abr_decision(decision.bitrate_kbps, decision.fps);
        }
    }

    pub fn notify_input_activity(&self) {
        self.capture_wake.notify();
    }

    pub fn switch_monitor(&self, monitor_index: usize) {
        let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        guard.request_monitor_switch(monitor_index);
        self.capture_wake.notify();
    }

    pub fn apply_viewport(
        &mut self,
        logical_width: u16,
        logical_height: u16,
        scale_factor_x100: u16,
        encode_max_width: u16,
        request_host_mode_match: bool,
    ) {
        let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        guard.apply_viewport(
            logical_width,
            logical_height,
            scale_factor_x100,
            encode_max_width,
            request_host_mode_match,
        );
        let new_max_w = guard.max_width;
        if guard.update_max_width {
            let (cw, ch) = self
                .capture_dims
                .lock()
                .map(|d| *d)
                .unwrap_or((1920, 1080));
            let (ew, eh) = compute_target_dims(cw as usize, ch as usize, new_max_w);
            if let Some(decision) = self.abr.update_resolution(ew, eh) {
                guard.apply_abr_decision(decision.bitrate_kbps, decision.fps);
            }
        }
        if guard.update_max_width || guard.update_host_mode {
            self.force_idr.store(true, Ordering::Relaxed);
            self.capture_wake.notify();
        }
    }

    pub fn restore_host_display(&self) {
        let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        guard.request_restore_host_mode();
        self.force_idr.store(true, Ordering::Relaxed);
        self.capture_wake.notify();
    }

    pub fn set_virtual_display(&self, enabled: bool, width: u16, height: u16, refresh_hz: u16, exclusive: bool) {
        let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        guard.request_virtual_display(enabled.then_some(VirtualDisplaySpec { width, height, refresh_hz, exclusive }));
        self.force_idr.store(true, Ordering::Relaxed);
        self.capture_wake.notify();
    }
    pub fn set_chroma_mode(&self, mode: ChromaMode) { self.chroma_mode.store(mode.to_wire_u8(), Ordering::Relaxed); self.capture_wake.notify(); }

    pub fn request_keyframe(&self) {
        self.force_idr.store(true, Ordering::Relaxed);
    }

    pub fn request_wake(&self) {
        self.wake_requested.store(true, Ordering::Relaxed);
        self.force_idr.store(true, Ordering::Relaxed);
        self.capture_wake.notify();
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.capture_wake.notify();
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn capturer_recreate_triggers_at_threshold_multiples() {
        assert!(!should_recreate_capturer(0));
        assert!(!should_recreate_capturer(4));
        assert!(should_recreate_capturer(5));
        assert!(!should_recreate_capturer(6));
        assert!(should_recreate_capturer(10));
    }

    #[test]
    fn capture_error_backoff_scales_exponentially_and_caps() {
        assert_eq!(compute_capture_error_backoff(1), Duration::from_millis(50));
        assert_eq!(compute_capture_error_backoff(2), Duration::from_millis(100));
        assert_eq!(compute_capture_error_backoff(3), Duration::from_millis(200));
        assert_eq!(compute_capture_error_backoff(4), Duration::from_millis(400));
        assert_eq!(compute_capture_error_backoff(5), Duration::from_millis(800));
        assert_eq!(compute_capture_error_backoff(6), Duration::from_millis(1500));
        assert_eq!(compute_capture_error_backoff(100), Duration::from_millis(1500));
    }

    #[test]
    fn compute_capture_interval_throttles_after_one_second_of_static_frames() {
        let active = compute_capture_interval(30, 0);
        assert!(active >= Duration::from_millis(33) && active <= Duration::from_millis(34));

        // At exactly 30 static frames (1 second), still active cadence
        assert_eq!(compute_capture_interval(30, 30), active);

        // Beyond 1 second of static frames, throttle to >= 150ms
        assert_eq!(compute_capture_interval(30, 31), Duration::from_millis(150));

        // Deep static streak throttles further to 300ms
        assert_eq!(compute_capture_interval(30, 91), Duration::from_millis(300));

        // Low FPS (5 fps = 200ms) keeps >= 200ms at moderate static streak
        assert_eq!(compute_capture_interval(5, 10), Duration::from_millis(200));
    }

    #[test]
    fn resolve_initial_stream_params_clamps_fps_and_applies_host_defaults() {
        let params = VideoPipelineParams {
            max_width: 1920,
            fps: 120,
            bitrate_kbps: 0,
            monitor_index: 0,
            default_monitor: 3,
            default_bitrate_kbps: 6000,
            color_bt709_full: true,
            codec_backend: CodecBackendPreference::Auto,
            client_video_caps: 0,
        };
        let (mon, fps, br) = resolve_initial_stream_params(&params, 2, 60);
        assert_eq!(mon, 1); // 3 % 2
        assert_eq!(fps, 60);
        assert_eq!(br, 6000);

        let (_, fps_120, _) = resolve_initial_stream_params(&params, 2, 120);
        assert_eq!(fps_120, 120);
    }

    #[test]
    fn dynamic_settings_record_abr_and_monitor_switch_flags() {
        let mut settings = DynamicStreamSettings {
            bitrate_kbps: 4000,
            fps: 30,
            monitor_index: 0,
            max_width: 1920,
            viewport_logical: (0, 0),
            viewport_scale_x100: 100,
            request_host_mode_match: false,
            reconfigure_encoder: false,
            switch_monitor: false,
            update_max_width: false,
            update_host_mode: false,
            restore_host_mode: false,
            pending_virtual_display: None,
        };
        settings.apply_abr_decision(2000, 20);
        assert!(settings.reconfigure_encoder);
        assert_eq!(settings.bitrate_kbps, 2000);
        assert_eq!(settings.fps, 20);

        settings.request_monitor_switch(2);
        assert!(settings.switch_monitor);
        assert_eq!(settings.monitor_index, 2);

        settings.apply_viewport(1440, 900, 200, 1280, true);
        assert!(settings.update_max_width);
        assert!(settings.update_host_mode);
        assert!(settings.request_host_mode_match);
        assert_eq!(settings.max_width, 1280);
        assert_eq!(settings.viewport_logical, (1440, 900));

        settings.request_restore_host_mode();
        assert!(settings.restore_host_mode);
        assert!(!settings.request_host_mode_match);
    }
}
