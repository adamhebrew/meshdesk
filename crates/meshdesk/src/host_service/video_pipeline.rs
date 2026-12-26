use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use bytes::Bytes;
use iroh::endpoint::Connection;
use meshdesk_media::{
    abr::AdaptiveController,
    capture::ScreenCapturer,
    codec::H264Encoder,
    convert::compute_target_dims,
    freshness::FreshnessSlot,
    input::MonitorBounds,
};
use meshdesk_proto::{
    CODEC_H264, ControlMessage, FLAG_KEYFRAME, InputEvent, VideoFrameHeader, write_video_frame,
};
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
    reconfigure_encoder: bool,
    switch_monitor: bool,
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

/// 根据目标帧率与连续静止帧计数计算采图间隔：静止超过 1 秒后平滑降频至 ≤6.6 FPS 以控制空闲 CPU。
pub(crate) fn compute_capture_interval(cur_fps: u8, static_streak: u32) -> Duration {
    let base_interval = Duration::from_secs_f64(1.0 / cur_fps.max(1) as f64);
    if static_streak > cur_fps as u32 {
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
    abr: AdaptiveController,
    settings: Arc<Mutex<DynamicStreamSettings>>,
}

impl VideoPipeline {
    /// 枚举本机显示器并计算初始编码尺寸与推流参数。
    pub fn probe_initial_layout(params: &VideoPipelineParams) -> Result<InitialStreamLayout> {
        let monitors = ScreenCapturer::list_monitors()?;
        if monitors.is_empty() {
            bail!("no monitors detected on host");
        }
        let monitor_count = monitors.len();
        let (monitor_index, fps, bitrate_kbps) =
            resolve_initial_stream_params(params, monitor_count);
        let monitor_bounds = monitors[monitor_index].bounds();
        let screen_width = monitor_bounds.width;
        let screen_height = monitor_bounds.height;
        let (enc_w, enc_h) = compute_target_dims(
            screen_width as usize,
            screen_height as usize,
            params.max_width as usize,
        );
        Ok(InitialStreamLayout {
            enc_width: enc_w as u16,
            enc_height: enc_h as u16,
            fps,
            bitrate_kbps,
            screen_width,
            screen_height,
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
        let active_max_width = Arc::new(AtomicUsize::new(layout.max_width as usize));
        let settings = Arc::new(Mutex::new(DynamicStreamSettings {
            bitrate_kbps: layout.bitrate_kbps,
            fps: layout.fps,
            monitor_index: layout.monitor_index,
            reconfigure_encoder: false,
            switch_monitor: false,
        }));
        let abr = AdaptiveController::new(layout.bitrate_kbps, layout.fps);
        let slot = FreshnessSlot::<OutgoingVideoFrame>::shared();

        let cap_stop = Arc::clone(&stop_flag);
        let cap_idr = Arc::clone(&force_idr);
        let cap_slot = Arc::clone(&slot);
        let cap_settings = Arc::clone(&settings);
        let cap_ctrl_tx = ctrl_tx;
        let cap_input_tx = input_tx;
        let cap_max_w = Arc::clone(&active_max_width);

        std::thread::Builder::new()
            .name("meshdesk-capture-encode".to_string())
            .spawn(move || {
                let mut capturer = match ScreenCapturer::by_index(layout.monitor_index) {
                    Ok(c) => c,
                    Err(err) => {
                        error!(%err, "failed to initialize screen capturer");
                        return;
                    }
                };
                let mut encoder = match H264Encoder::with_settings(
                    layout.max_width as usize,
                    layout.bitrate_kbps,
                    layout.fps,
                ) {
                    Ok(e) => e,
                    Err(err) => {
                        error!(%err, "failed to create H.264 encoder");
                        return;
                    }
                };

                let mut cur_fps = layout.fps;
                let mut frame_id = 1u64;
                let mut static_streak: u32 = 0;

                while !cap_stop.load(Ordering::Relaxed) {
                    let tick = Instant::now();

                    let (do_reconf, do_switch, target_br, target_fps, target_mon) = {
                        let mut guard = cap_settings.lock().unwrap_or_else(|e| e.into_inner());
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
                                let (ew, eh) = compute_target_dims(sw as usize, sh as usize, mw);
                                info!(
                                    monitor = new_cap.monitor_index(),
                                    sw, sh, ew, eh, "switched active monitor"
                                );
                                if let Some(tx) = &cap_input_tx {
                                    let _ = tx.try_send(InputCommand::UpdateBounds(new_cap.monitor_bounds()));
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
                    match encoder.encode_rgba_if_changed(
                        &captured.rgba,
                        captured.width,
                        captured.height,
                        need_idr,
                    ) {
                        Ok(Some(pkt)) if !pkt.data.is_empty() => {
                            static_streak = 0;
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
                            write_video_frame(&mut uni, &frame.header, &frame.payload).await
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

        Self {
            stop_flag,
            force_idr,
            abr,
            settings,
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

    pub fn request_keyframe(&self) {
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
    fn compute_capture_interval_throttles_after_one_second_of_static_frames() {
        let active = compute_capture_interval(30, 0);
        assert!(active >= Duration::from_millis(33) && active <= Duration::from_millis(34));

        // At exactly 30 static frames (1 second), still active cadence
        assert_eq!(compute_capture_interval(30, 30), active);

        // Beyond 1 second of static frames, throttle to >= 150ms
        assert_eq!(compute_capture_interval(30, 31), Duration::from_millis(150));

        // Low FPS (5 fps = 200ms) keeps 200ms rather than speeding up to 150ms
        assert_eq!(compute_capture_interval(5, 100), Duration::from_millis(200));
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
            reconfigure_encoder: false,
            switch_monitor: false,
        };
        settings.apply_abr_decision(2000, 20);
        assert!(settings.reconfigure_encoder);
        assert_eq!(settings.bitrate_kbps, 2000);
        assert_eq!(settings.fps, 20);

        settings.request_monitor_switch(2);
        assert!(settings.switch_monitor);
        assert_eq!(settings.monitor_index, 2);
    }
}
