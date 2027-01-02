//! 单会话同进程 QUIC 接收与事件驱动解码 Worker（并发读流、闭环 ABR/IDR/Watchdog 自愈、Datagram 鼠标、实时音频与剪贴板）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use iroh::Endpoint;
use meshdesk_media::abr::{AudioAutoMuteAction, AudioAutoMuteGuard};
use meshdesk_media::codec::{RecoveryDecision, VideoRecoveryTracker, VideoWatchdog, WatchdogAction};
use meshdesk_media::codec_backend::{
    CodecBackendPreference, create_video_decoder_for_codec, create_video_decoder_with_preference,
    detect_preferred_backend_for,
};
use meshdesk_media::convert::ColorSpace;
use meshdesk_media::clipboard_image::ClipboardImageReassembler;
use meshdesk_media::freshness::FreshnessSlot;
use meshdesk_media::i444_sharpen::decode_i444_sharpen_into;
use meshdesk_proto::{
    ALPN, ALPN_V2, CODEC_I444_SHARPEN, ControlMessage, ControlProtocol, HostDesktopState,
    InputEvent, MAX_CHAT_BYTES, MAX_CLIPBOARD_BYTES, VideoCodecKind, encode_mouse_move_datagram,
    read_control_frame, read_video_frame, write_control_frame,
};
use meshdesk_transport::path::{ActivePathKind, inspect_active_path};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Semaphore, mpsc as tokio_mpsc};
use tracing::{debug, warn};

use crate::console_tasks::RepaintHook;
use crate::render::frame_pool::{FrameBufferPool, FramePayload, VideoFrame};
use crate::state::session::{LinkPathKind, SessionId, SessionTelemetry};

use super::aux_workers::{AuxWorkersConfig, spawn_session_aux_workers};
use super::manager::{SessionEvent, SessionLaunchParams};
use super::reconnect::{AttemptOutcome, MAX_RECONNECT_ATTEMPTS, RECONNECT_RESET_WINDOW, compute_reconnect_delay, sleep_until_retry_or_stop};
use super::viewport_sync::{DecoderMetrics, unpack_dims};

struct EncodedPacket {
    frame_id: u64, pts_us: u64, codec: VideoCodecKind, is_i444_sharpen: bool,
    keyframe: bool, bt709_full: bool, payload: Bytes,
}

pub(super) struct RemoteWorkerConfig {
    pub session_id: SessionId,
    pub endpoint: Endpoint,
    pub rt_handle: TokioHandle,
    pub params: SessionLaunchParams,
    pub stop_flag: Arc<AtomicBool>,
    pub video_paused: Arc<AtomicBool>,
    pub muted_flag: Arc<AtomicBool>,
    pub clipboard_enabled: Arc<AtomicBool>,
    pub frame_pool: Arc<FrameBufferPool>,
    pub latest_frame: Arc<FreshnessSlot<VideoFrame>>,
    pub prio_tx: tokio_mpsc::Sender<ControlMessage>,
    pub prio_rx: tokio_mpsc::Receiver<ControlMessage>,
    pub ctrl_tx: tokio_mpsc::Sender<ControlMessage>,
    pub ctrl_rx: tokio_mpsc::Receiver<ControlMessage>,
    pub ev_tx: std_mpsc::Sender<SessionEvent>,
    pub repaint: RepaintHook,
}

pub(super) fn spawn_remote_worker(cfg: RemoteWorkerConfig) {
    let encoded_slot = FreshnessSlot::<EncodedPacket>::shared();
    let metrics = DecoderMetrics::shared();
    let codec_pref = CodecBackendPreference::resolve(cfg.params.codec_backend.as_deref());

    let (dec_in, dec_stop, dec_paused) = (
        Arc::clone(&encoded_slot),
        Arc::clone(&cfg.stop_flag),
        Arc::clone(&cfg.video_paused),
    );
    let (dec_pool, dec_out, dec_prio_tx, dec_metrics, dec_repaint, sid) = (
        Arc::clone(&cfg.frame_pool),
        Arc::clone(&cfg.latest_frame),
        cfg.prio_tx.clone(),
        Arc::clone(&metrics),
        Arc::clone(&cfg.repaint),
        cfg.session_id,
    );

    // 1) 专用解码线程：严格阻塞等待新帧（0 Hz 空闲），闭环 IDR 自愈、耗时 EMA 与缓冲池零泄漏复用
    let _ = std::thread::Builder::new()
        .name(format!("meshdesk-dec-{}", sid.0))
        .spawn(move || {
            let Ok(mut decoder) = create_video_decoder_with_preference(codec_pref) else {
                warn!(session = sid.0, "failed to initialize client video decoder");
                return;
            };
            dec_metrics.set_backend(decoder.backend_kind());
            debug!(backend = decoder.backend_kind().as_str(), session = sid.0, "initialized client video decoder backend");
            let mut tracker = VideoRecoveryTracker::new(Duration::from_millis(700));
            let mut last_byte_len: usize = 0;
            let mut logged_first_decode = false;

            while !dec_stop.load(Ordering::Relaxed) {
                let Some(pkt) = dec_in.wait_take_timeout(Duration::from_millis(120)) else { continue; };
                if dec_paused.load(Ordering::Relaxed) { continue; }
                if pkt.is_i444_sharpen {
                    let (mut reuse_buf, dec_t0) = (dec_pool.acquire(last_byte_len), Instant::now());
                    match decode_i444_sharpen_into(&pkt.payload, &mut reuse_buf) {
                        Ok(layout) => { dec_metrics.record_decoded(layout.width, layout.height, dec_t0.elapsed()); last_byte_len = reuse_buf.len(); if let Some(d) = dec_out.push_returning_evicted(VideoFrame { frame_id: pkt.frame_id, pts_us: pkt.pts_us, payload: FramePayload::Planar(layout), data: reuse_buf }) { dec_pool.release(d.data); } (dec_repaint)(); }
                        Err(err) => { dec_pool.release(reuse_buf); warn!(%err, session = sid.0, frame_id = pkt.frame_id, "hop5: i444 sharpen decode error"); }
                    }
                    continue;
                }
                if pkt.codec != decoder.codec_kind() {
                    match create_video_decoder_for_codec(codec_pref, pkt.codec) {
                        Ok(next) => { decoder = next; dec_metrics.set_backend(decoder.backend_kind()); tracker = VideoRecoveryTracker::new(Duration::from_millis(700)); }
                        Err(err) => { warn!(%err, codec = pkt.codec.as_str(), session = sid.0, "failed to switch decoder codec"); continue; }
                    }
                }
                match tracker.on_frame(pkt.frame_id, pkt.keyframe, Instant::now()) {
                    RecoveryDecision::Decode => dec_metrics.set_awaiting_idr(false),
                    RecoveryDecision::DropAwaitIdr { request_idr } => {
                        dec_metrics.set_awaiting_idr(true); dec_metrics.record_drop();
                        if request_idr { let _ = dec_prio_tx.try_send(ControlMessage::RequestKeyframe); }
                        continue;
                    }
                    RecoveryDecision::DropStale => { dec_metrics.record_drop(); continue; }
                }
                let cs = if pkt.bt709_full { ColorSpace::Bt709Full } else { ColorSpace::Bt601Studio };
                let mut reuse_buf = dec_pool.acquire(last_byte_len);
                let dec_t0 = Instant::now();
                match decoder.decode_to_planar_reuse(pkt.frame_id, &pkt.payload, cs, &mut reuse_buf) {
                    Ok(Some(layout)) => {
                        dec_metrics.set_backend(decoder.backend_kind());
                        dec_metrics.record_decoded(layout.width, layout.height, dec_t0.elapsed());
                        if !logged_first_decode {
                            logged_first_decode = true;
                            debug!(session = sid.0, frame_id = pkt.frame_id, width = layout.width, height = layout.height, format = ?layout.format, backend = decoder.backend_kind().as_str(), "hop5: decoded first planar video frame");
                        }
                        last_byte_len = reuse_buf.len();
                        if let Some(dropped) = dec_out.push_returning_evicted(VideoFrame {
                            frame_id: pkt.frame_id, pts_us: pkt.pts_us, payload: FramePayload::Planar(layout), data: reuse_buf,
                        }) {
                            dec_pool.release(dropped.data);
                        }
                        (dec_repaint)();
                    }
                    Ok(None) => {
                        dec_metrics.set_backend(decoder.backend_kind());
                        dec_pool.release(reuse_buf);
                        if !logged_first_decode {
                            debug!(session = sid.0, frame_id = pkt.frame_id, keyframe = pkt.keyframe, "hop5: decoder returned None before first frame");
                        }
                    }
                    Err(err) => {
                        dec_metrics.set_backend(decoder.backend_kind());
                        dec_pool.release(reuse_buf);
                        dec_metrics.set_awaiting_idr(true);
                        dec_metrics.record_drop();
                        if tracker.on_decode_error(Instant::now()) {
                            let _ = dec_prio_tx.try_send(ControlMessage::RequestKeyframe);
                        }
                        warn!(%err, session = sid.0, frame_id = pkt.frame_id, "hop5: decode frame error");
                    }
                }
            }
        });

    // 2) 同进程异步 QUIC 会话任务（共享全局 Tokio 运行时与 iroh::Endpoint）
    let rt = cfg.rt_handle.clone();
    rt.spawn(async move { run_quic_session_loop(cfg, encoded_slot, metrics).await });
}

fn emit_session_event(tx: &std_mpsc::Sender<SessionEvent>, r: &RepaintHook, ev: SessionEvent) {
    let _ = tx.send(ev);
    (r)();
}

async fn run_quic_session_loop(
    mut cfg: RemoteWorkerConfig,
    encoded_slot: Arc<FreshnessSlot<EncodedPacket>>,
    metrics: Arc<DecoderMetrics>,
) {
    let sid = cfg.session_id;
    let mut attempt: u32 = 0;
    let final_reason = loop {
        if cfg.stop_flag.load(Ordering::Relaxed) { break None; }
        let banner = if attempt == 0 { "正在建立 QUIC P2P/中继连接...".to_string() } else { format!("正在自动重连（第 {attempt}/{MAX_RECONNECT_ATTEMPTS} 次）...") };
        emit_session_event(&cfg.ev_tx, &cfg.repaint, SessionEvent::StatusBanner { session_id: sid, message: banner });
        match run_quic_session_attempt(&mut cfg, &encoded_slot, &metrics).await {
            AttemptOutcome::UserStopped => break None,
            AttemptOutcome::AuthRejected(reason) => break Some(reason),
            AttemptOutcome::TransientDisconnect { reason, stable_established } => {
                if stable_established { attempt = 0; }
                if attempt >= MAX_RECONNECT_ATTEMPTS { break Some(format!("{reason}（已重试 {MAX_RECONNECT_ATTEMPTS} 次仍未恢复）")); }
                attempt += 1;
                let delay = compute_reconnect_delay(attempt);
                warn!(session = sid.0, attempt, delay_secs = delay.as_secs(), %reason, "session disconnected; scheduling auto-reconnect");
                emit_session_event(&cfg.ev_tx, &cfg.repaint, SessionEvent::StatusBanner { session_id: sid, message: format!("{reason}，{} 秒后自动重连（第 {attempt}/{MAX_RECONNECT_ATTEMPTS} 次）...", delay.as_secs()) });
                if !sleep_until_retry_or_stop(delay, &cfg.stop_flag).await { break None; }
            }
        }
    };
    let user_stopped = cfg.stop_flag.swap(true, Ordering::Relaxed);
    if !user_stopped && let Some(reason) = final_reason {
        emit_session_event(&cfg.ev_tx, &cfg.repaint, SessionEvent::Disconnected { session_id: sid, reason });
    }
}

async fn run_quic_session_attempt(
    cfg: &mut RemoteWorkerConfig,
    encoded_slot: &Arc<FreshnessSlot<EncodedPacket>>,
    metrics: &Arc<DecoderMetrics>,
) -> AttemptOutcome {
    let sid = cfg.session_id;
    let (conn, protocol) = match cfg.endpoint.connect(cfg.params.addr.clone(), ALPN_V2).await {
        Ok(c) => (c, ControlProtocol::V2Binary),
        Err(_) => match cfg.endpoint.connect(cfg.params.addr.clone(), ALPN).await {
            Ok(c) => (c, ControlProtocol::V1Json),
            Err(err) => return if cfg.stop_flag.load(Ordering::Relaxed) { AttemptOutcome::UserStopped } else { AttemptOutcome::TransientDisconnect { reason: format!("连接失败：{err}"), stable_established: false } },
        },
    };
    if cfg.stop_flag.load(Ordering::Relaxed) { conn.close(0u32.into(), b"cancelled"); return AttemptOutcome::UserStopped; }
    let Ok((mut send, mut recv)) = conn.open_bi().await else {
        conn.close(0u32.into(), b"open_bi failed");
        return AttemptOutcome::TransientDisconnect { reason: "无法打开控制双向流".to_string(), stable_established: false };
    };
    let client_video_caps = detect_preferred_backend_for(CodecBackendPreference::resolve(cfg.params.codec_backend.as_deref())).to_video_caps_mask()
        | meshdesk_proto::VIDEO_CAP_VIRTUAL_DISPLAY_4K | meshdesk_proto::VIDEO_CAP_EXCLUSIVE_VIRTUAL_DISPLAY
        | meshdesk_proto::VIDEO_CAP_CURSOR_LAYER | meshdesk_proto::VIDEO_CAP_CHROMA_444 | meshdesk_proto::VIDEO_CAP_CLIPBOARD_IMAGE;
    let start = ControlMessage::StartStream {
        max_width: cfg.params.max_width, fps: cfg.params.fps, bitrate_kbps: cfg.params.bitrate_kbps,
        monitor_index: cfg.params.monitor_index, access_token: cfg.params.access_token.clone(),
        color_bt709_full: true, video_caps: client_video_caps,
    };
    if let Err(err) = write_control_frame(protocol, &mut send, &start).await {
        conn.close(0u32.into(), b"handshake failed");
        return AttemptOutcome::TransientDisconnect { reason: format!("发送握手失败：{err}"), stable_established: false };
    }
    let attempt_stop = Arc::new(AtomicBool::new(false));
    let clipboard_image_enabled = Arc::new(AtomicBool::new(false));
    let (clipboard_state, auto_muted) = spawn_session_aux_workers(AuxWorkersConfig {
        rt_handle: cfg.rt_handle.clone(), endpoint: cfg.endpoint.clone(), addr: cfg.params.addr.clone(),
        access_token: cfg.params.access_token.clone(), stop_flag: Arc::clone(&attempt_stop),
        video_paused: Arc::clone(&cfg.video_paused), user_muted: Arc::clone(&cfg.muted_flag),
        clipboard_enabled: Arc::clone(&cfg.clipboard_enabled), clipboard_image_enabled: Arc::clone(&clipboard_image_enabled),
        view_only: cfg.params.view_only, ctrl_tx: cfg.ctrl_tx.clone(),
    });
    let received_video_bytes = Arc::new(AtomicU64::new(0));
    let logged_first_rx = Arc::new(AtomicBool::new(false));
    let (vid_conn, vid_stop, vid_paused, vid_slot, vid_metrics, vid_bytes) = (
        conn.clone(), Arc::clone(&attempt_stop), Arc::clone(&cfg.video_paused),
        Arc::clone(encoded_slot), Arc::clone(metrics), Arc::clone(&received_video_bytes),
    );
    let video_task = tokio::spawn(async move {
        let sem = Arc::new(Semaphore::new(4));
        while !vid_stop.load(Ordering::Relaxed) {
            let Ok(permit) = Arc::clone(&sem).acquire_owned().await else { break; };
            let Ok(mut uni) = vid_conn.accept_uni().await else { break; };
            let (paused, slot, m, bytes_acc, first_rx) = (
                Arc::clone(&vid_paused), Arc::clone(&vid_slot), Arc::clone(&vid_metrics),
                Arc::clone(&vid_bytes), Arc::clone(&logged_first_rx),
            );
            tokio::spawn(async move {
                let _permit = permit;
                // 循环读流：同时兼容 Per-GoP 多帧单向流与旧版每帧单向流（EOF 自动退出）
                while let Ok((hdr, payload)) = read_video_frame(&mut uni).await {
                    bytes_acc.fetch_add(payload.len() as u64, Ordering::Relaxed);
                    if !first_rx.swap(true, Ordering::Relaxed) {
                        debug!(session = sid.0, frame_id = hdr.frame_id, bytes = payload.len(), keyframe = hdr.is_keyframe(), "hop4: received first video frame over QUIC");
                    }
                    if !paused.load(Ordering::Relaxed) {
                        let pkt = EncodedPacket {
                            frame_id: hdr.frame_id, pts_us: hdr.pts_us, codec: VideoCodecKind::from_wire_id(hdr.codec),
                            is_i444_sharpen: hdr.codec == CODEC_I444_SHARPEN,
                            keyframe: hdr.is_keyframe(), bt709_full: hdr.is_bt709_full(), payload,
                        };
                        if !slot.push_if_newer(pkt, |old, new| new.frame_id > old.frame_id) {
                            m.record_drop();
                        }
                    }
                }
            });
        }
    });

    // 控制流发送、Datagram 鼠标快车道、VideoWatchdog 首帧/卡死自愈与 1s 闭环遥测循环
    let mut telemetry = SessionTelemetry { bt709_full: true, bitrate_kbps: cfg.params.bitrate_kbps, monitor_count: 1, ..SessionTelemetry::default() };
    let mut audio_guard = AudioAutoMuteGuard::new();
    let mut watchdog = VideoWatchdog::new(Instant::now());
    let mut host_paused = false;
    let mut last_seen_decoded: u64 = 0;
    let mut stream_ready_at: Option<Instant> = None;
    let mut clipboard_img_reasm = ClipboardImageReassembler::new();
    let mut disconnect_reason: Option<String> = None;
    let mut auth_rejected: Option<String> = None;
    let mut feedback_tick = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(1), Duration::from_secs(1));
    feedback_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !cfg.stop_flag.load(Ordering::Relaxed) {
        tokio::select! {
            biased;
            Some(msg) = cfg.prio_rx.recv() => {
                if let Err(err) = write_control_frame(protocol, &mut send, &msg).await { disconnect_reason = Some(format!("控制指令发送失败：{err}")); break; }
            }
            Some(msg) = cfg.ctrl_rx.recv() => {
                if matches!(&msg, ControlMessage::Input(_)) { watchdog.on_user_input(Instant::now()); }
                if let ControlMessage::Input(InputEvent::MouseMove { x, y }) = &msg
                    && conn.send_datagram(Bytes::copy_from_slice(&encode_mouse_move_datagram(*x, *y))).is_ok()
                { continue; }
                if let Err(err) = write_control_frame(protocol, &mut send, &msg).await { disconnect_reason = Some(format!("控制流写入失败：{err}")); break; }
            }
            res = read_control_frame(protocol, &mut recv) => {
                match res {
                    Ok(Some(ControlMessage::StreamInfo { width, height, fps, screen_width, screen_height, monitor_index, monitor_count, capture_width, capture_height, encoder_backend, video_caps, .. })) => {
                        stream_ready_at.get_or_insert_with(Instant::now);
                        telemetry.encode_width = width; telemetry.encode_height = height; telemetry.decoded_fps = fps;
                        telemetry.capture_width = if capture_width > 0 { capture_width } else { screen_width };
                        telemetry.capture_height = if capture_height > 0 { capture_height } else { screen_height };
                        telemetry.monitor_index = monitor_index; telemetry.monitor_count = monitor_count.max(1); telemetry.host_video_caps = video_caps;
                        clipboard_image_enabled.store((video_caps & meshdesk_proto::VIDEO_CAP_CLIPBOARD_IMAGE) != 0, Ordering::Relaxed);
                        if !encoder_backend.is_empty() { telemetry.encoder_backend = encoder_backend; }
                        telemetry.decoder_backend = metrics.backend_str().to_string();
                        emit_session_event(&cfg.ev_tx, &cfg.repaint, SessionEvent::Telemetry { session_id: sid, telemetry: telemetry.clone() });
                    }
                    Ok(Some(ControlMessage::HostStatus { state, message })) => {
                        host_paused = !matches!(state, HostDesktopState::Active);
                        let locked = matches!(state, HostDesktopState::LockedOrSecureDesktop);
                        emit_session_event(&cfg.ev_tx, &cfg.repaint, SessionEvent::HostLocked { session_id: sid, locked, message });
                    }
                    Ok(Some(ControlMessage::AuthFailed { reason })) => { auth_rejected = Some(reason); break; }
                    Ok(Some(ControlMessage::ClipboardText { text })) => {
                        if cfg.clipboard_enabled.load(Ordering::Relaxed) && text.len() <= MAX_CLIPBOARD_BYTES
                            && let Err(err) = clipboard_state.apply_remote_text(text) { debug!(%err, session = sid.0, "failed to apply remote clipboard text"); }
                    }
                    Ok(Some(ControlMessage::ClipboardImageChunk { transfer_id, total_bytes, offset, sha256, data })) => {
                        if cfg.clipboard_enabled.load(Ordering::Relaxed)
                            && let Some(png) = clipboard_img_reasm.push_chunk(transfer_id, total_bytes, offset, sha256, &data)
                            && let Err(err) = clipboard_state.apply_remote_image_png(&png) { debug!(%err, session = sid.0, "failed to apply remote clipboard image"); }
                    }
                    Ok(Some(ControlMessage::ChatText { text })) => {
                        if !text.trim().is_empty() && text.len() <= MAX_CHAT_BYTES {
                            emit_session_event(&cfg.ev_tx, &cfg.repaint, SessionEvent::ChatMessage { session_id: sid, text });
                        }
                    }
                    Ok(Some(ControlMessage::CursorUpdate { x_norm, y_norm, visible, shape })) => {
                        emit_session_event(&cfg.ev_tx, &cfg.repaint, SessionEvent::CursorUpdate { session_id: sid, x_norm, y_norm, visible, shape });
                    }
                    Ok(None) => { disconnect_reason = Some("被控端已关闭远控连接".to_string()); break; }
                    Err(err) => { disconnect_reason = Some(format!("控制连接已中断：{err}")); break; }
                    Ok(Some(_)) => {}
                }
            }
            _ = feedback_tick.tick() => {
                let snap = inspect_active_path(&conn);
                let next_path = match snap.kind { ActivePathKind::Direct => LinkPathKind::DirectP2p, ActivePathKind::Relay => LinkPathKind::Relay, ActivePathKind::Unknown => LinkPathKind::Connecting };
                let rtt_ms_f32 = snap.rtt.map(|d| d.as_secs_f32() * 1000.0).unwrap_or(0.0);
                let next_rtt = rtt_ms_f32.round() as u32;
                let fps_now = metrics.decoded_frames.swap(0, Ordering::Relaxed).min(u8::MAX as u64) as u8;
                let total_dec = metrics.total_decoded_frames.load(Ordering::Relaxed);
                if total_dec > last_seen_decoded { last_seen_decoded = total_dec; watchdog.on_frame_received(Instant::now()); }
                if !cfg.video_paused.load(Ordering::Relaxed) {
                    match watchdog.tick(Instant::now(), metrics.awaiting_idr.load(Ordering::Relaxed), host_paused) {
                        WatchdogAction::Healthy => {}
                        WatchdogAction::RequestKeyframe { attempt } => {
                            warn!(session = sid.0, attempt, "video watchdog requesting keyframe");
                            if write_control_frame(protocol, &mut send, &ControlMessage::RequestKeyframe).await.is_err() { disconnect_reason = Some("请求关键帧失败，连接已断开".to_string()); break; }
                        }
                        WatchdogAction::ForceReconnect { reason } => { warn!(session = sid.0, reason, "video watchdog detected stream stall"); disconnect_reason = Some(reason.to_string()); break; }
                    }
                }
                let dropped_total = metrics.dropped_frames.load(Ordering::Relaxed);
                let decode_us_now = metrics.decode_ema_us.load(Ordering::Relaxed);
                let (dec_w, dec_h) = unpack_dims(metrics.decoded_dims.load(Ordering::Relaxed));
                let (next_enc_w, next_enc_h) = (if dec_w > 0 { dec_w } else { telemetry.encode_width }, if dec_h > 0 { dec_h } else { telemetry.encode_height });
                let live_kbps = ((received_video_bytes.swap(0, Ordering::Relaxed).saturating_mul(8)) / 1000).min(u32::MAX as u64) as u32;
                match audio_guard.on_tick(rtt_ms_f32, dropped_total) {
                    AudioAutoMuteAction::AutoMuted => auto_muted.store(true, Ordering::Relaxed),
                    AudioAutoMuteAction::AutoResumed => auto_muted.store(false, Ordering::Relaxed),
                    AudioAutoMuteAction::Unchanged => {}
                }
                let dec_backend = metrics.backend_str();
                let fb = ControlMessage::StreamFeedback { rtt_ms: rtt_ms_f32, decoded_fps: fps_now, dropped_frames: dropped_total, direct: matches!(snap.kind, ActivePathKind::Direct) };
                if let Err(err) = write_control_frame(protocol, &mut send, &fb).await { disconnect_reason = Some(format!("心跳反馈发送失败：{err}")); break; }
                if telemetry.path != next_path || telemetry.rtt_ms != next_rtt || telemetry.decoded_fps != fps_now || telemetry.decode_us != decode_us_now
                    || telemetry.dropped_frames != dropped_total || telemetry.bitrate_kbps != live_kbps || telemetry.encode_width != next_enc_w
                    || telemetry.encode_height != next_enc_h || telemetry.decoder_backend != dec_backend
                {
                    telemetry.path = next_path; telemetry.rtt_ms = next_rtt; telemetry.decoded_fps = fps_now; telemetry.decode_us = decode_us_now;
                    telemetry.dropped_frames = dropped_total; telemetry.bitrate_kbps = live_kbps; telemetry.encode_width = next_enc_w;
                    telemetry.encode_height = next_enc_h; telemetry.decoder_backend = dec_backend.to_string();
                    emit_session_event(&cfg.ev_tx, &cfg.repaint, SessionEvent::Telemetry { session_id: sid, telemetry: telemetry.clone() });
                }
            }
        }
    }
    attempt_stop.store(true, Ordering::Relaxed);
    video_task.abort();
    conn.close(0u32.into(), b"session closed");
    if cfg.stop_flag.load(Ordering::Relaxed) { AttemptOutcome::UserStopped }
    else if let Some(reason) = auth_rejected { AttemptOutcome::AuthRejected(reason) }
    else { AttemptOutcome::TransientDisconnect { reason: disconnect_reason.unwrap_or_else(|| "远控连接已断开".to_string()), stable_established: stream_ready_at.is_some_and(|t| t.elapsed() >= RECONNECT_RESET_WINDOW) } }
}
