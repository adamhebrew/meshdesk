//! 会话断线自动重连策略与可取消指数退避等待。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// 单次断线后最多自动重连次数。
pub(super) const MAX_RECONNECT_ATTEMPTS: u32 = 5;
/// 会话建立并稳定运行超过该时长后，下次断线重置重连计数。
pub(super) const RECONNECT_RESET_WINDOW: Duration = Duration::from_secs(10);

/// 单次 QUIC 会话尝试的退出分类。
pub(super) enum AttemptOutcome {
    /// 用户主动关闭会话，不重连。
    UserStopped,
    /// 被控端明确拒绝认证或权限不足，不重连。
    AuthRejected(String),
    /// 网络中断、看门狗触发或被控端临时断开，可按退避策略重连。
    TransientDisconnect {
        reason: String,
        stable_established: bool,
    },
}

/// 指数退避延迟：1s → 2s → 4s → 8s → 15s（封顶）。
pub(super) fn compute_reconnect_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(4);
    let secs = (1u64 << shift).min(15);
    Duration::from_secs(secs)
}

/// 在等待重连期间每 100ms 轮询 `stop_flag`，允许用户随时中断等待。
/// 返回 `true` 表示等待结束可发起重试，`false` 表示已被用户取消。
pub(super) async fn sleep_until_retry_or_stop(delay: Duration, stop_flag: &AtomicBool) -> bool {
    let step = Duration::from_millis(100);
    let mut elapsed = Duration::ZERO;
    while elapsed < delay {
        if stop_flag.load(Ordering::Relaxed) {
            return false;
        }
        let nap = (delay - elapsed).min(step);
        tokio::time::sleep(nap).await;
        elapsed += nap;
    }
    !stop_flag.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_delay_scales_exponentially_and_caps_at_15s() {
        assert_eq!(compute_reconnect_delay(1), Duration::from_secs(1));
        assert_eq!(compute_reconnect_delay(2), Duration::from_secs(2));
        assert_eq!(compute_reconnect_delay(3), Duration::from_secs(4));
        assert_eq!(compute_reconnect_delay(4), Duration::from_secs(8));
        assert_eq!(compute_reconnect_delay(5), Duration::from_secs(15));
        assert_eq!(compute_reconnect_delay(99), Duration::from_secs(15));
    }

    #[tokio::test]
    async fn sleep_until_retry_returns_false_immediately_when_stopped() {
        let stop = AtomicBool::new(true);
        assert!(!sleep_until_retry_or_stop(Duration::from_secs(5), &stop).await);

        let running = AtomicBool::new(false);
        assert!(sleep_until_retry_or_stop(Duration::from_millis(20), &running).await);
    }
}
