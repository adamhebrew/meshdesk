//! 单会话同进程 QUIC 接收与事件驱动解码 Worker（并发读流、闭环 ABR/IDR 反馈与 Datagram 鼠标）。

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use iroh::Endpoint;
use meshdesk_media::codec::{RecoveryDecision, VideoRecoveryTracker};
use meshdesk_media::codec_backend::{
    CodecBackendKind, CodecBackendPreference, create_video_decoder_with_preference,
};
use meshdesk_media::convert::ColorSpace;
use meshdesk_media::freshness::FreshnessSlot;
use meshdesk_proto::{
    ALPN, ALPN_V2, ControlMessage, ControlProtocol, HostDesktopState, InputEvent,
    encode_mouse_move_datagram, read_control_frame, read_video_frame, write_control_frame,
};
use meshdesk_transport::path::{ActivePathKind, inspect_active_path};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Semaphore, mpsc as tokio_mpsc};
use tracing::debug;

use crate::console_tasks::RepaintHook;
use crate::render::frame_pool::{FrameBufferPool, RgbaFrame};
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
    pub prio_tx: tokio_mpsc::Sender<ControlMessage>,
    pub prio_rx: tokio_mpsc::Receiver<ControlMessage>,
    pub ctrl_rx: tokio_mpsc::Receiver<ControlMessage>,
    pub ev_tx: std_mpsc::Sender<SessionEvent>,
    pub repaint: RepaintHook,
}

pub(super) fn spawn_remote_worker(cfg: RemoteWorkerConfig) {
    let encoded_slot = FreshnessSlot::<EncodedPacket>::shared();
    let decoded_frames = Arc::new(AtomicU64::new(0));
    let dropped_frames = Arc::new(AtomicU64::new(0));
    let active_decoder_backend = Arc::new(AtomicU8::new(CodecBackendKind::OpenH264Software.to_u8()));
    let codec_pref = CodecBackendPreference::resolve(cfg.params.codec_backend.as_deref());

    let dec_in = Arc::clone(&encoded_slot);
    let dec_stop = Arc::clone(&cfg.stop_flag);
    let dec_paused = Arc::clone(&cfg.video_paused);
    let dec_pool = Arc::clone(&cfg.frame_pool);
    let dec_out = Arc::clone(&cfg.latest_frame);
    let dec_prio_tx = cfg.prio_tx.clone();
    let dec_decoded = Arc::clone(&decoded_frames);
    let dec_dropped = Arc::clone(&dropped_frames);
    let dec_backend = Arc::clone(&active_decoder_backend);
    let dec_repaint = Arc::clone(&cfg.repaint);
    let sid = cfg.session_id;

    // 1) 专用解码线程：严格阻塞等待新帧（0 Hz 空闲），闭环 IDR 自愈与缓冲池零泄漏复用
    let _ = std::thread::Builder::new()
        .name(format!("meshdesk-dec-{}", sid.0))
        .spawn(move || {
            let Ok(mut decoder) = create_video_decoder_with_preference(codec_pref) else {
                return;
            };
            dec_backend.store(decoder.backend_kind().to_u8(), Ordering::Relaxed);
            debug!(backend = decoder.backend_kind().as_str(), session = sid.0, "initialized client video decoder backend");
            let mut tracker = VideoRecoveryTracker::new(Duration::from_millis(700));
            let mut last_byte_len: usize = 0;

            while !dec_stop.load(Ordering::Relaxed) {
                let Some(pkt) = dec_in.wait_take_timeout(Duration::from_millis(120)) else {
                    continue;
                };
                if dec_paused.load(Ordering::Relaxed) {
                    continue;
                }
                match tracker.on_frame(pkt.frame_id, pkt.keyframe, Instant::now()) {
                    RecoveryDecision::Decode => {}
                    RecoveryDecision::DropAwaitIdr { request_idr } => {
                        dec_dropped.fetch_add(1, Ordering::Relaxed);
                        if request_idr {
                            let _ = dec_prio_tx.try_send(ControlMessage::RequestKeyframe);
                        }
                        continue;
                    }
                    RecoveryDecision::DropStale => {
                        dec_dropped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
                let cs = if pkt.bt709_full {
                    ColorSpace::Bt709Full
                } else {
                    ColorSpace::Bt601Studio
                };
                let mut reuse_rgba = dec_pool.acquire(last_byte_len);
                match decoder.decode_to_rgba_reuse(
                    pkt.frame_id,
                    &pkt.payload,
                    cs,
                    &mut reuse_rgba,
                ) {
                    Ok(Some((width, height))) => {
                        dec_backend.store(decoder.backend_kind().to_u8(), Ordering::Relaxed);
                        last_byte_len = reuse_rgba.len();
                        dec_decoded.fetch_add(1, Ordering::Relaxed);
                        let prev = dec_out.push_returning_evicted(RgbaFrame {
                            frame_id: pkt.frame_id,
                            pts_us: pkt.pts_us,
                            width,
                            height,
                            rgba: reuse_rgba,
                        });
                        if let Some(dropped) = prev {
                            dec_pool.release(dropped.rgba);
                        }
                        // 仅在真正产出新帧时唤醒 UI 线程重绘
                        (dec_repaint)();
                    }
                    Ok(None) => {
                        dec_backend.store(decoder.backend_kind().to_u8(), Ordering::Relaxed);
                        dec_pool.release(reuse_rgba);
                    }
                    Err(err) => {
                        dec_backend.store(decoder.backend_kind().to_u8(), Ordering::Relaxed);
                        dec_pool.release(reuse_rgba);
                        dec_dropped.fetch_add(1, Ordering::Relaxed);
                        if tracker.on_decode_error(Instant::now()) {
                            let _ = dec_prio_tx.try_send(ControlMessage::RequestKeyframe);
                        }
                        debug!(%err, session = sid.0, "decode frame error");
                    }
                }
            }
        });

    // 2) 同进程异步 QUIC 会话任务（共享全局 Tokio 运行时与 iroh::Endpoint）
    let rt = cfg.rt_handle.clone();
    rt.spawn(async move {
        run_quic_session_loop(
            cfg,
            encoded_slot,
            decoded_frames,
            dropped_frames,
            active_decoder_backend,
        )
        .await;
    });
}

async fn run_quic_session_loop(
    mut cfg: RemoteWorkerConfig,
    encoded_slot: Arc<FreshnessSlot<EncodedPacket>>,
    decoded_frames: Arc<AtomicU64>,
    dropped_frames: Arc<AtomicU64>,
    active_decoder_backend: Arc<AtomicU8>,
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

    let (conn, protocol) = match cfg.endpoint.connect(cfg.params.addr.clone(), ALPN_V2).await {
        Ok(c) => (c, ControlProtocol::V2Binary),
        Err(_) => match cfg.endpoint.connect(cfg.params.addr.clone(), ALPN).await {
            Ok(c) => (c, ControlProtocol::V1Json),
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
        },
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
    if let Err(err) = write_control_frame(protocol, &mut send, &start).await {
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

    // 有界并发接收视频单向流（最多 4 路并发读流，消除接收端队头阻塞 + 保序防旧帧覆盖）
    let vid_conn = conn.clone();
    let vid_stop = Arc::clone(&cfg.stop_flag);
    let vid_paused = Arc::clone(&cfg.video_paused);
    let vid_slot = Arc::clone(&encoded_slot);
    let vid_dropped = Arc::clone(&dropped_frames);
    let video_task = tokio::spawn(async move {
        let sem = Arc::new(Semaphore::new(4));
        while !vid_stop.load(Ordering::Relaxed) {
            let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
                break;
            };
            let Ok(mut uni) = vid_conn.accept_uni().await else {
                break;
            };
            let paused = Arc::clone(&vid_paused);
            let slot = Arc::clone(&vid_slot);
            let dropped = Arc::clone(&vid_dropped);
            tokio::spawn(async move {
                let _permit = permit;
                if let Ok((hdr, payload)) = read_video_frame(&mut uni).await
                    && !paused.load(Ordering::Relaxed)
                {
                    let inserted = slot.push_if_newer(
                        EncodedPacket {
                            frame_id: hdr.frame_id,
                            pts_us: hdr.pts_us,
                            keyframe: hdr.is_keyframe(),
                            bt709_full: hdr.is_bt709_full(),
                            payload,
                        },
                        |old, new| new.frame_id > old.frame_id,
                    );
                    if !inserted {
                        dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });

    // 控制流发送、Datagram 鼠标快车道与 1s 闭环 StreamFeedback 遥测循环
    let mut telemetry = SessionTelemetry {
        bt709_full: true,
        bitrate_kbps: cfg.params.bitrate_kbps,
        monitor_count: 1,
        ..SessionTelemetry::default()
    };
    let mut feedback_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    feedback_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !cfg.stop_flag.load(Ordering::Relaxed) {
        tokio::select! {
            biased;
            Some(msg) = cfg.prio_rx.recv() => {
                if write_control_frame(protocol, &mut send, &msg).await.is_err() {
                    break;
                }
            }
            Some(msg) = cfg.ctrl_rx.recv() => {
                if let ControlMessage::Input(InputEvent::MouseMove { x, y }) = &msg {
                    let dg = encode_mouse_move_datagram(*x, *y);
                    if conn.send_datagram(Bytes::copy_from_slice(&dg)).is_ok() {
                        continue;
                    }
                }
                if write_control_frame(protocol, &mut send, &msg).await.is_err() {
                    break;
                }
            }
            res = read_control_frame(protocol, &mut recv) => {
                match res {
                    Ok(Some(ControlMessage::StreamInfo {
                        width, height, fps, screen_width, screen_height,
                        monitor_index, monitor_count, capture_width, capture_height,
                        encoder_backend, ..
                    })) => {
                        telemetry.encode_width = width;
                        telemetry.encode_height = height;
                        telemetry.capture_width = if capture_width > 0 { capture_width } else { screen_width };
                        telemetry.capture_height = if capture_height > 0 { capture_height } else { screen_height };
                        telemetry.decoded_fps = fps;
                        telemetry.monitor_index = monitor_index;
                        telemetry.monitor_count = monitor_count.max(1);
                        if !encoder_backend.is_empty() {
                            telemetry.encoder_backend = encoder_backend;
                        }
                        telemetry.decoder_backend = CodecBackendKind::from_u8(
                            active_decoder_backend.load(Ordering::Relaxed),
                        )
                        .as_str()
                        .to_string();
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
            _ = feedback_tick.tick() => {
                let snap = inspect_active_path(&conn);
                let next_path = match snap.kind {
                    ActivePathKind::Direct => LinkPathKind::DirectP2p,
                    ActivePathKind::Relay => LinkPathKind::Relay,
                    ActivePathKind::Unknown => LinkPathKind::Connecting,
                };
                let rtt_ms_f32 = snap.rtt.map(|d| d.as_secs_f32() * 1000.0).unwrap_or(0.0);
                let next_rtt = rtt_ms_f32.round() as u32;
                let fps_now = decoded_frames.swap(0, Ordering::Relaxed).min(u8::MAX as u64) as u8;
                let dropped_total = dropped_frames.load(Ordering::Relaxed);
                let dec_backend = CodecBackendKind::from_u8(
                    active_decoder_backend.load(Ordering::Relaxed),
                )
                .as_str();
                let fb = ControlMessage::StreamFeedback {
                    rtt_ms: rtt_ms_f32,
                    decoded_fps: fps_now,
                    dropped_frames: dropped_total,
                    direct: matches!(snap.kind, ActivePathKind::Direct),
                };
                if write_control_frame(protocol, &mut send, &fb).await.is_err() {
                    break;
                }
                if telemetry.path != next_path
                    || telemetry.rtt_ms != next_rtt
                    || telemetry.decoded_fps != fps_now
                    || telemetry.decoder_backend != dec_backend
                {
                    telemetry.path = next_path;
                    telemetry.rtt_ms = next_rtt;
                    telemetry.decoded_fps = fps_now;
                    telemetry.decoder_backend = dec_backend.to_string();
                    notify(&cfg.ev_tx, &cfg.repaint, SessionEvent::Telemetry { session_id: sid, telemetry: telemetry.clone() });
                }
            }
        }
    }

    cfg.stop_flag.store(true, Ordering::Relaxed);
    video_task.abort();
    conn.close(0u32.into(), b"session closed");
}
