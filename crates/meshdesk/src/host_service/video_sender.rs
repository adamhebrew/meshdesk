//! 被控端 QUIC 单向视频流异步发送协程（Per-GoP 单向流 + IDR 抢占 reset + 旧端单帧流兼容）。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use iroh::endpoint::{Connection, SendStream};
use meshdesk_media::freshness::FreshnessSlot;
use meshdesk_proto::{VideoFrameHeader, write_video_frame};
use tokio::sync::Notify;
use tracing::{debug, warn};

use super::session_guard::PipelineExitSignal;

/// 单帧 QUIC 单向流发送超时：超过 1.5s 立即 reset 该流并强补下一帧 IDR，杜绝队头永久卡死。
pub(super) const VIDEO_SEND_TIMEOUT: Duration = Duration::from_millis(1500);
/// 连续发送失败达到阈值才终止发送循环（瞬态丢包/切换路径不退出循环）。
pub(super) const MAX_CONSECUTIVE_SEND_FAILURES: u32 = 8;
/// 新 IDR 抢占或超时重置旧 GoP 单向流时使用的应用错误码。
const GOP_PREEMPT_RESET_CODE: u32 = 0x1002;

pub(super) struct OutgoingVideoFrame {
    pub header: VideoFrameHeader,
    pub payload: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendRecoveryAction {
    ContinueForceIdr,
    StopPipeline,
}

/// Per-GoP QUIC 单向流调度决策（纯函数，供确定性单测验证）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GopStreamAction {
    /// 旧客户端兼容模式：每帧独立 `open_uni()` 并在写完后 `finish()`。
    OpenPerFrameAndFinish,
    /// Per-GoP 模式复用当前活跃 GoP 流发送 P 帧（零 `open_uni` 开销）。
    ReuseActiveGop,
    /// Per-GoP 模式新开 GoP 流（优雅 `finish` 旧流后再开新流）。
    FinishPrevAndOpenNewGop,
    /// Per-GoP 模式抢占重置旧 GoP 流（`reset(0x1002)` 后立即开新流）。
    ResetPrevAndOpenNewGop,
    /// 当前无活跃 GoP 流，直接开新 GoP 流。
    OpenNewGop,
}

pub(crate) fn decide_gop_stream_action(
    gop_stream_enabled: bool,
    has_active_stream: bool,
    is_keyframe: bool,
    prev_stream_stalled: bool,
) -> GopStreamAction {
    if !gop_stream_enabled {
        return GopStreamAction::OpenPerFrameAndFinish;
    }
    if !has_active_stream {
        return GopStreamAction::OpenNewGop;
    }
    if is_keyframe {
        if prev_stream_stalled {
            GopStreamAction::ResetPrevAndOpenNewGop
        } else {
            GopStreamAction::FinishPrevAndOpenNewGop
        }
    } else if prev_stream_stalled {
        GopStreamAction::ResetPrevAndOpenNewGop
    } else {
        GopStreamAction::ReuseActiveGop
    }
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

/// 启动纯异步视频帧发送任务：通过 `Notify` 唤醒替代每帧 `spawn_blocking`，支持 Per-GoP 流复用与 IDR 抢占。
pub(super) fn spawn_video_sender_task(
    tx_conn: Connection,
    tx_stop: Arc<AtomicBool>,
    tx_force_idr: Arc<AtomicBool>,
    tx_slot: Arc<FreshnessSlot<OutgoingVideoFrame>>,
    tx_notify: Arc<Notify>,
    exit_signal: PipelineExitSignal,
    gop_stream_enabled: bool,
) {
    tokio::spawn(async move {
        let mut health = SendHealthGuard::new(MAX_CONSECUTIVE_SEND_FAILURES);
        let mut active_gop: Option<SendStream> = None;
        let mut prev_stalled = false;
        let mut logged_first_sent = false;
        let mut fatal_reason: Option<&'static str> = None;

        while !tx_stop.load(Ordering::Relaxed) {
            let frame = match tx_slot.try_take() {
                Some(f) => f,
                None => {
                    let _ =
                        tokio::time::timeout(Duration::from_millis(100), tx_notify.notified())
                            .await;
                    let Some(f) = tx_slot.try_take() else {
                        continue;
                    };
                    f
                }
            };

            let action = decide_gop_stream_action(
                gop_stream_enabled,
                active_gop.is_some(),
                frame.header.is_keyframe(),
                prev_stalled,
            );
            match action {
                GopStreamAction::FinishPrevAndOpenNewGop => {
                    if let Some(mut old) = active_gop.take() {
                        let _ = old.finish();
                    }
                }
                GopStreamAction::ResetPrevAndOpenNewGop => {
                    if let Some(mut old) = active_gop.take() {
                        let _ = old.reset(GOP_PREEMPT_RESET_CODE.into());
                    }
                    prev_stalled = false;
                }
                GopStreamAction::OpenPerFrameAndFinish
                | GopStreamAction::ReuseActiveGop
                | GopStreamAction::OpenNewGop => {}
            }

            let mut uni = match active_gop.take() {
                Some(s) => s,
                None => match tokio::time::timeout(VIDEO_SEND_TIMEOUT, tx_conn.open_uni()).await {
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
                                fatal_reason = Some("被控端视频单向流打开连续失败，连接已断开");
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
                                fatal_reason = Some("被控端视频单向流打开持续超时");
                                break;
                            }
                        }
                    }
                },
            };

            match tokio::time::timeout(
                VIDEO_SEND_TIMEOUT,
                write_video_frame(&mut uni, &frame.header, &frame.payload),
            )
            .await
            {
                Ok(Ok(())) => {
                    if gop_stream_enabled {
                        active_gop = Some(uni);
                        prev_stalled = false;
                    } else {
                        let _ = uni.finish();
                    }
                    health.on_success();
                    if !logged_first_sent {
                        logged_first_sent = true;
                        debug!(
                            frame_id = frame.header.frame_id,
                            bytes = frame.payload.len(),
                            keyframe = frame.header.is_keyframe(),
                            gop_stream = gop_stream_enabled,
                            "hop3: sent first video frame over QUIC uni-stream"
                        );
                    }
                }
                Ok(Err(err)) => {
                    let _ = uni.reset(GOP_PREEMPT_RESET_CODE.into());
                    prev_stalled = true;
                    debug!(%err, frame_id = frame.header.frame_id, "transient video write error; forcing IDR");
                    match health.on_failure(tx_conn.close_reason().is_some()) {
                        SendRecoveryAction::ContinueForceIdr => {
                            tx_force_idr.store(true, Ordering::Relaxed);
                            continue;
                        }
                        SendRecoveryAction::StopPipeline => {
                            warn!(%err, "stopping video sender after repeated write errors");
                            fatal_reason = Some("被控端视频帧写入 QUIC 流连续失败");
                            break;
                        }
                    }
                }
                Err(_) => {
                    let _ = uni.reset(GOP_PREEMPT_RESET_CODE.into());
                    prev_stalled = true;
                    warn!(frame_id = frame.header.frame_id, "video frame send timed out (1.5s); resetting stream and forcing IDR");
                    match health.on_failure(tx_conn.close_reason().is_some()) {
                        SendRecoveryAction::ContinueForceIdr => {
                            tx_force_idr.store(true, Ordering::Relaxed);
                            continue;
                        }
                        SendRecoveryAction::StopPipeline => {
                            warn!("stopping video sender after repeated send timeouts");
                            fatal_reason = Some("被控端视频帧发送持续超时");
                            break;
                        }
                    }
                }
            }
        }

        if let Some(mut old) = active_gop.take() {
            let _ = old.finish();
        }
        if !tx_stop.swap(true, Ordering::Relaxed) {
            let reason = fatal_reason.unwrap_or("被控端视频发送协程意外终止");
            warn!(reason, "video sender exited unexpectedly; notifying session guard");
            exit_signal.notify_fatal(reason);
            tx_conn.close(2u32.into(), b"video pipeline stopped");
        }
    });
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
    fn gop_stream_action_covers_legacy_reuse_and_idr_preemption() {
        // 旧端兼容模式：始终每帧独立流
        assert_eq!(
            decide_gop_stream_action(false, false, true, false),
            GopStreamAction::OpenPerFrameAndFinish
        );
        assert_eq!(
            decide_gop_stream_action(false, true, false, false),
            GopStreamAction::OpenPerFrameAndFinish
        );

        // Per-GoP：首帧无流 -> OpenNewGop；后续 P 帧 -> ReuseActiveGop
        assert_eq!(
            decide_gop_stream_action(true, false, true, false),
            GopStreamAction::OpenNewGop
        );
        assert_eq!(
            decide_gop_stream_action(true, true, false, false),
            GopStreamAction::ReuseActiveGop
        );

        // Per-GoP：健康流遇新 IDR -> FinishPrevAndOpenNewGop；阻塞流遇新 IDR -> ResetPrevAndOpenNewGop
        assert_eq!(
            decide_gop_stream_action(true, true, true, false),
            GopStreamAction::FinishPrevAndOpenNewGop
        );
        assert_eq!(
            decide_gop_stream_action(true, true, true, true),
            GopStreamAction::ResetPrevAndOpenNewGop
        );
    }
}
