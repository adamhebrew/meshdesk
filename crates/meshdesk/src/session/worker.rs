//! 单会话同进程 QUIC 接收与事件驱动解码 Worker（零轮询，1A 后台暂停时零解码开销）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use iroh::Endpoint;
use meshdesk_media::codec::{H264Decoder, RecoveryDecision, VideoRecoveryTracker};
use meshdesk_media::convert::ColorSpace;
use meshdesk_media::freshness::FreshnessSlot;
use meshdesk_proto::{
    ALPN, ControlMessage, HostDesktopState, read_frame, read_video_frame, write_frame,
};
use meshdesk_transport::path::{ActivePathKind, inspect_active_path};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::mpsc as tokio_mpsc;
use tracing::debug;

use crate::console_tasks::RepaintHook;
use crate::render::frame_pool::{FrameBufferPool, RgbaFrame, pack_xrgb_into_rgba};
use crate::state::session::{LinkPathKind, SessionId, SessionTelemetry};

use super::manager::{SessionEvent, SessionLaunchParams};

struct EncodedPacket {
    frame_id: u64,
    pts_us: u64,
    keyframe: bool,
    bt709_full: bool,
    payload: Bytes,
}

pub(super) struct RemoteWorkerConfig {
    pub session_id: SessionId,
    pub endpoint: Endpoint,
    pub rt_handle: TokioHandle,
    pub params: SessionLaunchParams,
    pub stop_flag: Arc<AtomicBool>,
    pub video_paused: Arc<AtomicBool>,
    pub frame_pool: Arc<FrameBufferPool>,
    pub latest_frame: Arc<FreshnessSlot<RgbaFrame>>,
    pub prio_rx: tokio_mpsc::Receiver<ControlMessage>,
    pub ctrl_rx: tokio_mpsc::Receiver<ControlMessage>,
    pub ev_tx: std_mpsc::Sender<SessionEvent>,
    pub repaint: RepaintHook,
}

pub(super) fn spawn_remote_worker(cfg: RemoteWorkerConfig) {
    let encoded_slot = FreshnessSlot::<EncodedPacket>::shared();
    let dec_in = Arc::clone(&encoded_slot);
    let dec_stop = Arc::clone(&cfg.stop_flag);
    let dec_paused = Arc::clone(&cfg.video_paused);
    let dec_pool = Arc::clone(&cfg.frame_pool);
    let dec_out = Arc::clone(&cfg.latest_frame);
    let dec_repaint = Arc::clone(&cfg.repaint);
    let sid = cfg.session_id;

    // 1) 专用解码线程：严格阻塞等待新帧（0 Hz 空闲），后台暂停时直接丢弃不解码
    let _ = std::thread::Builder::new()
        .name(format!("meshdesk-dec-{}", sid.0))
        .spawn(move || {
            let Ok(mut decoder) = H264Decoder::new() else {
                return;
            };
            let mut tracker = VideoRecoveryTracker::new(Duration::from_millis(700));
            let mut scratch_xrgb: Vec<u32> = Vec::new();

            while !dec_stop.load(Ordering::Relaxed) {
                let Some(pkt) = dec_in.wait_take_timeout(Duration::from_millis(120)) else {
                    if dec_paused.load(Ordering::Relaxed) && scratch_xrgb.capacity() > 0 {
                        scratch_xrgb = Vec::new();
                    }
                    continue;
                };
                if dec_paused.load(Ordering::Relaxed) {
                    if scratch_xrgb.capacity() > 0 {
                        scratch_xrgb = Vec::new();
                    }
                    continue;
                }
                match tracker.on_frame(pkt.frame_id, pkt.keyframe, Instant::now()) {
                    RecoveryDecision::Decode => {}
                    RecoveryDecision::DropAwaitIdr { .. } | RecoveryDecision::DropStale => continue,
                }
                let cs = if pkt.bt709_full {
                    ColorSpace::Bt709Full
                } else {
                    ColorSpace::Bt601Studio
                };
                let buf = std::mem::take(&mut scratch_xrgb);
                match decoder.decode_to_display_with_color_into(
                    pkt.frame_id,
                    pkt.pts_us,
                    &pkt.payload,
                    cs,
                    buf,
                ) {
                    Ok(Some(decoded)) => {
                        let byte_len = decoded.width * decoded.height * 4;
                        let mut rgba = dec_pool.acquire(byte_len);
                        pack_xrgb_into_rgba(&decoded.xrgb, &mut rgba);
                        scratch_xrgb = decoded.xrgb;
                        let prev = dec_out.push_returning_evicted(RgbaFrame {
                            frame_id: decoded.frame_id,
                            pts_us: decoded.pts_us,
                            width: decoded.width,
                            height: decoded.height,
                            rgba,
                        });
                        if let Some(dropped) = prev {
                            dec_pool.release(dropped.rgba);
                        }
                        // 仅在真正产出新帧时唤醒 UI 线程重绘
                        (dec_repaint)();
                    }
                    Ok(None) => {}
                    Err(err) => debug!(%err, session = sid.0, "decode frame error"),
                }
            }
        });

    // 2) 同进程异步 QUIC 会话任务（共享全局 Tokio 运行时与 iroh::Endpoint）
    let rt = cfg.rt_handle.clone();
    rt.spawn(async move {
        run_quic_session_loop(cfg, encoded_slot).await;
    });
}

async fn run_quic_session_loop(
    mut cfg: RemoteWorkerConfig,
    encoded_slot: Arc<FreshnessSlot<EncodedPacket>>,
) {
    let sid = cfg.session_id;
    let notify = |tx: &std_mpsc::Sender<SessionEvent>, r: &RepaintHook, ev: SessionEvent| {
        let _ = tx.send(ev);
        (r)();
    };

    notify(
        &cfg.ev_tx,
        &cfg.repaint,
        SessionEvent::StatusBanner {
            session_id: sid,
            message: "正在建立 QUIC P2P/中继连接...".to_string(),
        },
    );

    let conn = match cfg.endpoint.connect(cfg.params.addr.clone(), ALPN).await {
        Ok(c) => c,
        Err(err) => {
            notify(
                &cfg.ev_tx,
                &cfg.repaint,
                SessionEvent::Disconnected {
                    session_id: sid,
                    reason: format!("连接失败：{err}"),
                },
            );
            return;
        }
    };

    let Ok((mut send, mut recv)) = conn.open_bi().await else {
        notify(
            &cfg.ev_tx,
            &cfg.repaint,
            SessionEvent::Disconnected {
                session_id: sid,
                reason: "无法打开控制双向流".to_string(),
            },
        );
        return;
    };

    let start = ControlMessage::StartStream {
        max_width: cfg.params.max_width,
        fps: cfg.params.fps,
        bitrate_kbps: cfg.params.bitrate_kbps,
        monitor_index: cfg.params.monitor_index,
        access_token: cfg.params.access_token.clone(),
        color_bt709_full: true,
    };
    if let Err(err) = write_frame(&mut send, &start).await {
        notify(
            &cfg.ev_tx,
            &cfg.repaint,
            SessionEvent::Disconnected {
                session_id: sid,
                reason: format!("发送握手失败：{err}"),
            },
        );
        return;
    }

    // 接收视频单向流任务
    let vid_conn = conn.clone();
    let vid_stop = Arc::clone(&cfg.stop_flag);
    let vid_paused = Arc::clone(&cfg.video_paused);
    let vid_slot = Arc::clone(&encoded_slot);
    let video_task = tokio::spawn(async move {
        while !vid_stop.load(Ordering::Relaxed) {
            let Ok(mut uni) = vid_conn.accept_uni().await else {
                break;
            };
            if let Ok((hdr, payload)) = read_video_frame(&mut uni).await
                && !vid_paused.load(Ordering::Relaxed)
            {
                vid_slot.push(EncodedPacket {
                    frame_id: hdr.frame_id,
                    pts_us: hdr.pts_us,
                    keyframe: hdr.is_keyframe(),
                    bt709_full: hdr.is_bt709_full(),
                    payload,
                });
            }
        }
    });

    // 控制流发送与接收循环
    let mut telemetry = SessionTelemetry {
        bt709_full: true,
        bitrate_kbps: cfg.params.bitrate_kbps,
        monitor_count: 1,
        ..SessionTelemetry::default()
    };
    let mut path_tick = tokio::time::interval(Duration::from_secs(2));
    path_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !cfg.stop_flag.load(Ordering::Relaxed) {
        tokio::select! {
            biased;
            Some(msg) = cfg.prio_rx.recv() => {
                if write_frame(&mut send, &msg).await.is_err() {
                    break;
                }
            }
            Some(msg) = cfg.ctrl_rx.recv() => {
                if write_frame(&mut send, &msg).await.is_err() {
                    break;
                }
            }
            res = read_frame::<_, ControlMessage>(&mut recv) => {
                match res {
                    Ok(Some(ControlMessage::StreamInfo {
                        width, height, fps, screen_width, screen_height,
                        monitor_index, monitor_count, capture_width, capture_height, ..
                    })) => {
                        telemetry.encode_width = width;
                        telemetry.encode_height = height;
                        telemetry.capture_width = if capture_width > 0 { capture_width } else { screen_width };
                        telemetry.capture_height = if capture_height > 0 { capture_height } else { screen_height };
                        telemetry.decoded_fps = fps;
                        telemetry.monitor_index = monitor_index;
                        telemetry.monitor_count = monitor_count.max(1);
                        notify(&cfg.ev_tx, &cfg.repaint, SessionEvent::Telemetry { session_id: sid, telemetry: telemetry.clone() });
                    }
                    Ok(Some(ControlMessage::HostStatus { state, message })) => {
                        let locked = matches!(state, HostDesktopState::LockedOrSecureDesktop);
                        notify(&cfg.ev_tx, &cfg.repaint, SessionEvent::HostLocked { session_id: sid, locked, message });
                    }
                    Ok(Some(ControlMessage::AuthFailed { reason })) => {
                        notify(&cfg.ev_tx, &cfg.repaint, SessionEvent::Disconnected { session_id: sid, reason });
                        break;
                    }
                    Ok(None) | Err(_) => break,
                    Ok(Some(_)) => {}
                }
            }
            _ = path_tick.tick() => {
                let snap = inspect_active_path(&conn);
                let next_path = match snap.kind {
                    ActivePathKind::Direct => LinkPathKind::DirectP2p,
                    ActivePathKind::Relay => LinkPathKind::Relay,
                    ActivePathKind::Unknown => LinkPathKind::Connecting,
                };
                let next_rtt = snap.rtt.map(|d| d.as_millis() as u32).unwrap_or(0);
                if telemetry.path != next_path || telemetry.rtt_ms != next_rtt {
                    telemetry.path = next_path;
                    telemetry.rtt_ms = next_rtt;
                    notify(&cfg.ev_tx, &cfg.repaint, SessionEvent::Telemetry { session_id: sid, telemetry: telemetry.clone() });
                }
            }
        }
    }

    cfg.stop_flag.store(true, Ordering::Relaxed);
    video_task.abort();
    conn.close(0u32.into(), b"session closed");
}
