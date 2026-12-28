use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use bytes::Bytes;
use iroh::endpoint::Connection;
use meshdesk_media::{
    abr::{AdaptiveController, recommended_bitrate_kbps},
    capture::ScreenCapturer,
    codec::H264Encoder,
    convert::{ColorSpace, compute_target_dims},
    display_mode::{DisplayModeGuard, ModeSwitchOutcome, list_usable_display_modes},
    freshness::FreshnessSlot,
    input::MonitorBounds,
    power::{
        DisplayAwakeGuard, attach_thread_to_active_input_desktop, is_input_desktop_accessible,
        wake_display_now,
    },
};
use meshdesk_proto::{
    CODEC_H264, ControlMessage, DISPLAY_PROTOCOL_V2_HOST_MODE, FLAG_COLOR_BT709_FULL,
    FLAG_KEYFRAME, HostDesktopState, INPUT_PROTOCOL_V2_SCANCODE, InputEvent, PlatformOs,
    RemoteDisplayModeInfo, VideoFrameHeader, write_video_frame,
};
use meshdesk_transport::config::default_data_dir;
use tokio::sync::mpsc as tokio_mpsc;
use tracing::{debug, error, info, warn};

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
}

struct OutgoingVideoFrame {
    header: VideoFrameHeader,
    payload: Bytes,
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
}

impl DynamicStreamSettings {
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
) -> (usize, u8, u32) {
    let fps = params.fps.clamp(5, 60);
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

/// 单帧 QUIC 单向流发送超时：超过 1.5s 立即 reset 该流并强补下一帧 IDR，杜绝队头永久卡死。
const VIDEO_SEND_TIMEOUT: Duration = Duration::from_millis(1500);
/// 连续发送失败达到阈值才终止发送循环（瞬态丢包/切换路径不退出循环）。
const MAX_CONSECUTIVE_SEND_FAILURES: u32 = 8;
/// 连续采图失败达到阈值自动重建 `ScreenCapturer`（兼容 Windows UAC/锁屏与 macOS 休眠唤醒）。
const CAPTURE_RECREATE_THRESHOLD: u32 = 5;
/// 周期性检测显示器分辨率 / DPI / 虚拟桌面原点变化的轮询间隔。
const MONITOR_BOUNDS_POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendRecoveryAction {
    ContinueForceIdr,
    StopPipeline,
}

/// 发送端 QUIC 视频流健康守卫：瞬态错误强制下一帧 IDR 并继续运行，仅连接关闭或连续失联超限时退出。
#[derive(Debug, Clone)]
pub(crate) struct SendHealthGuard {
    consecutive_failures: u32,
    max_failures: u32,
}

impl SendHealthGuard {
    pub(crate) fn new(max_failures: u32) -> Self {
        Self {
            consecutive_failures: 0,
            max_failures: max_failures.max(1),
        }
    }

    pub(crate) fn on_success(&mut self) {
        self.consecutive_failures = 0;
    }

    pub(crate) fn on_failure(&mut self, conn_closed: bool) -> SendRecoveryAction {
        if conn_closed {
            return SendRecoveryAction::StopPipeline;
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= self.max_failures {
            SendRecoveryAction::StopPipeline
        } else {
            SendRecoveryAction::ContinueForceIdr
        }
    }
}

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
    max_width: usize,
    fps: u8,
) {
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
    let _ = ctrl_tx.try_send(ControlMessage::StreamInfo {
        width: ew as u16,
        height: eh as u16,
        fps,
        codec: "h264".to_string(),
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
    stop_flag: Arc<AtomicBool>,
    force_idr: Arc<AtomicBool>,
    wake_requested: Arc<AtomicBool>,
    abr: AdaptiveController,
    settings: Arc<Mutex<DynamicStreamSettings>>,
    capture_dims: Arc<Mutex<(u16, u16)>>,
}

impl VideoPipeline {
    /// 枚举本机显示器并计算初始编码尺寸与推流参数。
    pub fn probe_initial_layout(params: &VideoPipelineParams) -> Result<InitialStreamLayout> {
        let monitors = ScreenCapturer::list_monitors()?;
        if monitors.is_empty() {
            bail!("no monitors detected on host");
        }
        let monitor_count = monitors.len();
        let (monitor_index, fps, raw_bitrate_kbps) =
            resolve_initial_stream_params(params, monitor_count);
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
            recommended_bitrate_kbps(enc_w, enc_h, fps, true).max(raw_bitrate_kbps.min(16_000))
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
        })
    }

    /// 启动后台采图编码线程与 QUIC 单向流发送任务。
    pub fn start(
        layout: InitialStreamLayout,
        connection: Connection,
        ctrl_tx: tokio_mpsc::Sender<ControlMessage>,
        input_tx: Option<mpsc::SyncSender<InputCommand>>,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let force_idr = Arc::new(AtomicBool::new(false));
        let wake_requested = Arc::new(AtomicBool::new(false));
        let active_max_width = Arc::new(AtomicUsize::new(layout.max_width as usize));
        let capture_dims = Arc::new(Mutex::new((layout.capture_width, layout.capture_height)));
        let settings = Arc::new(Mutex::new(DynamicStreamSettings {
            bitrate_kbps: layout.bitrate_kbps,
            fps: layout.fps,
            monitor_index: layout.monitor_index,
            max_width: layout.max_width as usize,
            viewport_logical: (0, 0),
            viewport_scale_x100: 100,
            request_host_mode_match: false,
            reconfigure_encoder: false,
            switch_monitor: false,
            update_max_width: false,
            update_host_mode: false,
            restore_host_mode: false,
        }));
        let abr = AdaptiveController::new(layout.bitrate_kbps, layout.fps);
        let slot = FreshnessSlot::<OutgoingVideoFrame>::shared();

        let cap_stop = Arc::clone(&stop_flag);
        let cap_idr = Arc::clone(&force_idr);
        let cap_wake = Arc::clone(&wake_requested);
        let cap_slot = Arc::clone(&slot);
        let cap_settings = Arc::clone(&settings);
        let cap_dims_shared = Arc::clone(&capture_dims);
        let cap_ctrl_tx = ctrl_tx;
        let cap_input_tx = input_tx;
        let cap_max_w = Arc::clone(&active_max_width);

        std::thread::Builder::new()
            .name("meshdesk-capture-encode".to_string())
            .spawn(move || {
                // 活跃远控期间持有系统防息屏/防休眠断言与物理分辨率回滚守卫，并在启动时主动唤醒显示器
                let _awake_guard = DisplayAwakeGuard::acquire();
                let mut display_guard = DisplayModeGuard::new(default_data_dir());
                let _ = attach_thread_to_active_input_desktop();
                wake_display_now();

                let mut capturer = match ScreenCapturer::by_index(layout.monitor_index) {
                    Ok(c) => c,
                    Err(err) => {
                        error!(%err, "failed to initialize screen capturer");
                        let _ = cap_ctrl_tx.try_send(ControlMessage::AuthFailed {
                            reason: format!("被控端屏幕采集启动失败：{err}"),
                        });
                        return;
                    }
                };
                let mut encoder = match H264Encoder::with_settings_and_color(
                    layout.max_width as usize,
                    layout.bitrate_kbps,
                    layout.fps,
                    layout.color_space,
                ) {
                    Ok(e) => e,
                    Err(err) => {
                        error!(%err, "failed to create H.264 encoder");
                        let _ = cap_ctrl_tx.try_send(ControlMessage::AuthFailed {
                            reason: format!("被控端 H.264 编码器初始化失败：{err}"),
                        });
                        return;
                    }
                };
                let color_flag = if layout.color_space == ColorSpace::Bt709Full {
                    FLAG_COLOR_BT709_FULL
                } else {
                    0
                };

                let mut cur_fps = layout.fps;
                let mut cur_mon = layout.monitor_index;
                let mut cur_bounds = capturer.monitor_bounds();
                let mut last_bounds_poll = Instant::now();
                let mut last_frame_dims: Option<(usize, usize)> = None;
                let mut reported_host_state = HostDesktopState::Active;
                let mut frame_id = 1u64;
                let mut static_streak: u32 = 0;
                let mut capture_error_streak: u32 = 0;

                while !cap_stop.load(Ordering::Relaxed) {
                    let tick = Instant::now();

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
                                    cap_max_w.load(Ordering::Relaxed),
                                    cur_fps,
                                );
                                capturer = new_cap;
                                encoder.force_keyframe();
                                info!(monitor = cur_mon, bounds = ?cur_bounds, "host wake refreshed capturer");
                            }
                            Err(err) => warn!(%err, "host wake failed to refresh capturer"),
                        }
                        cap_idr.store(true, Ordering::Relaxed);
                    }

                    let (
                        do_reconf,
                        do_switch,
                        do_max_w,
                        do_host_mode,
                        do_restore_host_mode,
                        target_br,
                        target_fps,
                        target_mon,
                        target_max_w,
                        vp_logical,
                        vp_scale_x100,
                        req_host_mode,
                    ) = {
                        let mut guard = cap_settings.lock().unwrap_or_else(|e| e.into_inner());
                        let reconf = guard.reconfigure_encoder;
                        let sw = guard.switch_monitor;
                        let umw = guard.update_max_width;
                        let uhm = guard.update_host_mode;
                        let rhm = guard.restore_host_mode;
                        guard.reconfigure_encoder = false;
                        guard.switch_monitor = false;
                        guard.update_max_width = false;
                        guard.update_host_mode = false;
                        guard.restore_host_mode = false;
                        (
                            reconf,
                            sw,
                            umw,
                            uhm,
                            rhm,
                            guard.bitrate_kbps,
                            guard.fps,
                            guard.monitor_index,
                            guard.max_width,
                            guard.viewport_logical,
                            guard.viewport_scale_x100,
                            guard.request_host_mode_match,
                        )
                    };

                    if do_switch {
                        if display_guard.restore_now() {
                            std::thread::sleep(Duration::from_millis(120));
                        }
                        match ScreenCapturer::by_index(target_mon) {
                            Ok(new_cap) => {
                                let (sw, sh) = new_cap.screen_dimensions();
                                let (cw, ch) = new_cap.physical_dimensions();
                                let mw = cap_max_w.load(Ordering::Relaxed);
                                let (ew, eh) = compute_target_dims(cw as usize, ch as usize, mw);
                                info!(
                                    monitor = new_cap.monitor_index(),
                                    sw, sh, cw, ch, ew, eh, "switched active monitor"
                                );
                                if let Ok(mut d) = cap_dims_shared.lock() {
                                    *d = (cw, ch);
                                }
                                emit_stream_info(
                                    &cap_ctrl_tx,
                                    &cap_input_tx,
                                    &new_cap,
                                    Some((cw, ch)),
                                    mw,
                                    cur_fps,
                                );
                                cur_mon = new_cap.monitor_index();
                                cur_bounds = new_cap.monitor_bounds();
                                last_frame_dims = None;
                                capturer = new_cap;
                                capture_error_streak = 0;
                                encoder.force_keyframe();
                            }
                            Err(err) => warn!(%err, "failed to switch monitor"),
                        }
                    }

                    if do_restore_host_mode && display_guard.restore_now() {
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
                                cap_max_w.load(Ordering::Relaxed),
                                cur_fps,
                            );
                            capturer = new_cap;
                            encoder.force_keyframe();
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
                                    cap_max_w.load(Ordering::Relaxed),
                                    cur_fps,
                                );
                                capturer = new_cap;
                                encoder.force_keyframe();
                            }
                        }
                    }

                    if do_max_w {
                        cap_max_w.store(target_max_w, Ordering::Relaxed);
                        if encoder.set_max_width(target_max_w) {
                            info!(max_width = target_max_w, "dynamic viewport updated encode max_width");
                            let cur_cap = cap_dims_shared.lock().ok().map(|d| *d);
                            emit_stream_info(
                                &cap_ctrl_tx,
                                &cap_input_tx,
                                &capturer,
                                cur_cap,
                                target_max_w,
                                cur_fps,
                            );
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

                    // 周期性检测运行期分辨率、DPI 缩放或虚拟桌面原点变化并热同步输入边界
                    if last_bounds_poll.elapsed() >= MONITOR_BOUNDS_POLL_INTERVAL {
                        last_bounds_poll = Instant::now();
                        // Windows LocalSystem 服务模式下按 2s 节拍同步活动输入桌面，避免每帧触发 Win32 系统调用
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
                                        cap_max_w.load(Ordering::Relaxed),
                                        cur_fps,
                                    );
                                    capturer = new_cap;
                                    encoder.force_keyframe();
                                }
                            }
                        }
                    }

                    let captured = match capturer.capture() {
                        Ok(f) => {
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
                                        cap_max_w.load(Ordering::Relaxed),
                                        cur_fps,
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
                                        cap_max_w.load(Ordering::Relaxed),
                                        cur_fps,
                                    );
                                    capturer = new_cap;
                                }
                                encoder.force_keyframe();
                            }
                            last_frame_dims = Some(dims);
                            f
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
                                            cap_max_w.load(Ordering::Relaxed),
                                            cur_fps,
                                        );
                                        cur_mon = new_cap.monitor_index();
                                        cur_bounds = new_cap.monitor_bounds();
                                        last_frame_dims = None;
                                        capturer = new_cap;
                                        capture_error_streak = 0;
                                        encoder.force_keyframe();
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
                    };

                    let need_idr = cap_idr.swap(false, Ordering::Relaxed);
                    match encoder.encode_rgba_if_changed(
                        &captured.rgba,
                        captured.width,
                        captured.height,
                        need_idr,
                    ) {
                        Ok(Some(pkt)) if !pkt.data.is_empty() => {
                            static_streak = 0;
                            let flags = (if pkt.keyframe { FLAG_KEYFRAME } else { 0 }) | color_flag;
                            let header = VideoFrameHeader {
                                frame_id,
                                pts_us: now_us(),
                                width: pkt.width,
                                height: pkt.height,
                                codec: CODEC_H264,
                                flags,
                                payload_len: pkt.data.len() as u32,
                            };
                            if cap_slot.push_and_report_drop(OutgoingVideoFrame {
                                header,
                                payload: pkt.data,
                            }) {
                                // 发送端背压淘汰了未发出的编码帧：下一帧强制 IDR，防止下游参考帧断裂花屏
                                cap_idr.store(true, Ordering::Relaxed);
                            }
                            frame_id += 1;
                        }
                        Ok(Some(_)) => {
                            static_streak = 0;
                        }
                        Ok(None) => {
                            static_streak = static_streak.saturating_add(1);
                            // 静止超过 250ms 后补发 1 帧高码率高清 IDR，消除运动编码残余模糊
                            match encoder.encode_still_refinement_if_due(
                                &captured.rgba,
                                captured.width,
                                captured.height,
                                Instant::now(),
                            ) {
                                Ok(Some(pkt)) if !pkt.data.is_empty() => {
                                    let flags =
                                        (if pkt.keyframe { FLAG_KEYFRAME } else { 0 }) | color_flag;
                                    let header = VideoFrameHeader {
                                        frame_id,
                                        pts_us: now_us(),
                                        width: pkt.width,
                                        height: pkt.height,
                                        codec: CODEC_H264,
                                        flags,
                                        payload_len: pkt.data.len() as u32,
                                    };
                                    if cap_slot.push_and_report_drop(OutgoingVideoFrame {
                                        header,
                                        payload: pkt.data,
                                    }) {
                                        cap_idr.store(true, Ordering::Relaxed);
                                    }
                                    frame_id += 1;
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    warn!(%err, "still-frame refinement encode failed");
                                }
                            }
                        }
                        Err(err) => {
                            warn!(%err, "H.264 encode failed");
                        }
                    }

                    let target_interval = compute_capture_interval(cur_fps, static_streak);
                    let elapsed = tick.elapsed();
                    if elapsed < target_interval {
                        std::thread::sleep(target_interval - elapsed);
                    }
                }
                info!(dropped = cap_slot.dropped_count(), "capture/encode loop stopped");
            })
            .ok();

        let tx_conn = connection;
        let tx_stop = Arc::clone(&stop_flag);
        let tx_force_idr = Arc::clone(&force_idr);
        let tx_slot = Arc::clone(&slot);
        tokio::spawn(async move {
            let mut health = SendHealthGuard::new(MAX_CONSECUTIVE_SEND_FAILURES);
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

                let open_res = tokio::time::timeout(VIDEO_SEND_TIMEOUT, tx_conn.open_uni()).await;
                let mut uni = match open_res {
                    Ok(Ok(u)) => u,
                    Ok(Err(err)) => {
                        debug!(%err, "failed to open video uni-stream");
                        match health.on_failure(tx_conn.close_reason().is_some()) {
                            SendRecoveryAction::ContinueForceIdr => {
                                tx_force_idr.store(true, Ordering::Relaxed);
                                continue;
                            }
                            SendRecoveryAction::StopPipeline => {
                                warn!(%err, "stopping video sender after connection/open failure");
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        warn!("open_uni timed out after 1.5s; forcing IDR on next frame");
                        match health.on_failure(tx_conn.close_reason().is_some()) {
                            SendRecoveryAction::ContinueForceIdr => {
                                tx_force_idr.store(true, Ordering::Relaxed);
                                continue;
                            }
                            SendRecoveryAction::StopPipeline => {
                                warn!("stopping video sender after repeated open_uni timeouts");
                                break;
                            }
                        }
                    }
                };

                match tokio::time::timeout(
                    VIDEO_SEND_TIMEOUT,
                    write_video_frame(&mut uni, &frame.header, &frame.payload),
                )
                .await
                {
                    Ok(Ok(())) => {
                        let _ = uni.finish();
                        health.on_success();
                    }
                    Ok(Err(err)) => {
                        let _ = uni.reset(1u32.into());
                        debug!(%err, frame_id = frame.header.frame_id, "transient video write error; forcing IDR");
                        match health.on_failure(tx_conn.close_reason().is_some()) {
                            SendRecoveryAction::ContinueForceIdr => {
                                tx_force_idr.store(true, Ordering::Relaxed);
                                continue;
                            }
                            SendRecoveryAction::StopPipeline => {
                                warn!(%err, "stopping video sender after repeated write errors");
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = uni.reset(1u32.into());
                        warn!(frame_id = frame.header.frame_id, "video frame send timed out (1.5s); resetting stream and forcing IDR");
                        match health.on_failure(tx_conn.close_reason().is_some()) {
                            SendRecoveryAction::ContinueForceIdr => {
                                tx_force_idr.store(true, Ordering::Relaxed);
                                continue;
                            }
                            SendRecoveryAction::StopPipeline => {
                                warn!("stopping video sender after repeated send timeouts");
                                break;
                            }
                        }
                    }
                }
            }
            // 若发送协程因连续失败非正常退出，立即联动终止采图线程并关闭 QUIC 连接，杜绝“控制流活着、视频流死了”的半死状态
            if !tx_stop.swap(true, Ordering::Relaxed) {
                warn!("video sender exited unexpectedly; closing connection to trigger clean reconnect");
                tx_conn.close(2u32.into(), b"video pipeline stopped");
            }
        });

        Self {
            stop_flag,
            force_idr,
            wake_requested,
            abr,
            settings,
            capture_dims,
        }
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

    pub fn switch_monitor(&self, monitor_index: usize) {
        let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        guard.request_monitor_switch(monitor_index);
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
        }
    }

    pub fn restore_host_display(&self) {
        let mut guard = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        guard.request_restore_host_mode();
        self.force_idr.store(true, Ordering::Relaxed);
    }

    pub fn request_keyframe(&self) {
        self.force_idr.store(true, Ordering::Relaxed);
    }

    pub fn request_wake(&self) {
        self.wake_requested.store(true, Ordering::Relaxed);
        self.force_idr.store(true, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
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
    fn send_health_guard_recovers_on_transient_errors_and_stops_on_close_or_limit() {
        let mut guard = SendHealthGuard::new(3);
        assert_eq!(guard.on_failure(false), SendRecoveryAction::ContinueForceIdr);
        assert_eq!(guard.on_failure(false), SendRecoveryAction::ContinueForceIdr);
        guard.on_success();
        assert_eq!(guard.on_failure(false), SendRecoveryAction::ContinueForceIdr);
        assert_eq!(guard.on_failure(false), SendRecoveryAction::ContinueForceIdr);
        assert_eq!(guard.on_failure(false), SendRecoveryAction::StopPipeline);

        let mut guard2 = SendHealthGuard::new(5);
        assert_eq!(guard2.on_failure(true), SendRecoveryAction::StopPipeline);
    }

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
        };
        let (mon, fps, br) = resolve_initial_stream_params(&params, 2);
        assert_eq!(mon, 1); // 3 % 2
        assert_eq!(fps, 60);
        assert_eq!(br, 6000);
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
