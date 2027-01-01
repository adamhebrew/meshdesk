//! 被控端 QUIC 单向视频流异步发送协程（`tokio::sync::Notify` 零 `spawn_blocking` 唤醒）。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use iroh::endpoint::Connection;
use meshdesk_media::freshness::FreshnessSlot;
use meshdesk_proto::{VideoFrameHeader, write_video_frame};
use tokio::sync::Notify;
use tracing::{debug, warn};

use super::session_guard::PipelineExitSignal;

/// 单帧 QUIC 单向流发送超时：超过 1.5s 立即 reset 该流并强补下一帧 IDR，杜绝队头永久卡死。
pub(super) const VIDEO_SEND_TIMEOUT: Duration = Duration::from_millis(1500);
/// 连续发送失败达到阈值才终止发送循环（瞬态丢包/切换路径不退出循环）。
pub(super) const MAX_CONSECUTIVE_SEND_FAILURES: u32 = 8;

pub(super) struct OutgoingVideoFrame {
    pub header: VideoFrameHeader,
    pub payload: Bytes,
}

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

/// 启动纯异步视频帧发送任务：通过 `Notify` 唤醒替代每帧 `spawn_blocking`，消除阻塞线程池调度开销。
pub(super) fn spawn_video_sender_task(
    tx_conn: Connection,
    tx_stop: Arc<AtomicBool>,
    tx_force_idr: Arc<AtomicBool>,
    tx_slot: Arc<FreshnessSlot<OutgoingVideoFrame>>,
    tx_notify: Arc<Notify>,
    exit_signal: PipelineExitSignal,
) {
    tokio::spawn(async move {
        let mut health = SendHealthGuard::new(MAX_CONSECUTIVE_SEND_FAILURES);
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
                    if !logged_first_sent {
                        logged_first_sent = true;
                        debug!(
                            frame_id = frame.header.frame_id,
                            bytes = frame.payload.len(),
                            keyframe = frame.header.is_keyframe(),
                            "hop3: sent first video frame over QUIC uni-stream"
                        );
                    }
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
                            fatal_reason = Some("被控端视频帧写入 QUIC 流连续失败");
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
                            fatal_reason = Some("被控端视频帧发送持续超时");
                            break;
                        }
                    }
                }
            }
        }
        // 若发送协程因连续失败非正常退出，立即联动通知 SessionHandler 终止并关闭 QUIC 连接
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
}
