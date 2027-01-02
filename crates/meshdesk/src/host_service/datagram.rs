//! 被控端输入注入线程、采集线程输入唤醒信号与 QUIC 不可靠数据报（Datagram）高频鼠标移动接收任务。
//!
//! 仅在 `StartStream` 鉴权通过并启用输入注入后启动：
//! - `MouseMove` 走 10 字节不可靠 Datagram，彻底消除与控制流按键/点击之间的队头阻塞；
//! - 点击、按键、滚轮等需要严格可靠投递的事件继续走控制双向流；
//! - 任一输入到达时通过 `CaptureWakeSignal` 立即唤醒深度静止降频中的采集线程，将首帧响应压低至 <5ms。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use iroh::endpoint::Connection;
use meshdesk_media::input::{InputInjector, MonitorBounds};
use meshdesk_proto::decode_mouse_move_datagram;
use tracing::{debug, warn};

use super::video_pipeline::InputCommand;

/// 采集线程输入/控制事件即时唤醒信号（`Condvar` 替代死等 `sleep`，零轮询开销）。
pub(super) struct CaptureWakeSignal {
    seq: Mutex<u64>,
    cv: Condvar,
}

impl CaptureWakeSignal {
    pub(super) fn new() -> Self {
        Self {
            seq: Mutex::new(0),
            cv: Condvar::new(),
        }
    }

    pub(super) fn snapshot(&self) -> u64 {
        *self.seq.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn notify(&self) {
        let mut seq = self.seq.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        self.cv.notify_one();
    }

    /// 最多等待 `timeout`；若期间收到 `notify()` 立即提前返回 `true`。
    pub(super) fn wait_for(&self, seen_seq: u64, timeout: Duration) -> bool {
        if timeout.is_zero() {
            return false;
        }
        let guard = self.seq.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != seen_seq {
            return true;
        }
        let (guard, _) = self
            .cv
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        *guard != seen_seq
    }
}

pub(super) fn spawn_datagram_input_loop(
    connection: Connection,
    input_tx: mpsc::SyncSender<InputCommand>,
    stop_flag: Arc<AtomicBool>,
    capture_wake: Arc<CaptureWakeSignal>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while !stop_flag.load(Ordering::Relaxed) {
            let bytes = match connection.read_datagram().await {
                Ok(b) => b,
                Err(err) => {
                    debug!(%err, "datagram input reader stopped");
                    break;
                }
            };
            if let Some(ev) = decode_mouse_move_datagram(&bytes) {
                meshdesk_media::power::wake_display_throttled(5000);
                capture_wake.notify();
                let _ = input_tx.try_send(InputCommand::Event(ev));
            }
        }
    })
}

pub(super) fn spawn_input_injector_thread(
    bounds: MonitorBounds,
    rx: mpsc::Receiver<InputCommand>,
) {
    std::thread::Builder::new()
        .name("meshdesk-input-injector".to_string())
        .spawn(move || {
            let mut injector = match InputInjector::new_with_bounds(bounds) {
                Ok(inj) => inj,
                Err(err) => {
                    warn!(
                        %err,
                        os = %std::env::consts::OS,
                        "input injector unavailable (macOS: enable Accessibility in System Settings -> Privacy & Security; Windows: run with matching elevation for UAC windows)"
                    );
                    return;
                }
            };
            // 仅在启动时与注入失败时按需附着活动桌面，避免每个鼠标事件触发 Win32 OpenInputDesktop/SetThreadDesktop。
            let _ = meshdesk_media::power::attach_thread_to_active_input_desktop();
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    InputCommand::Event(ev) => {
                        if let Err(err) = injector.apply(ev.clone()) {
                            if meshdesk_media::power::attach_thread_to_active_input_desktop() {
                                if let Err(retry_err) = injector.apply(ev) {
                                    debug!(%retry_err, "input event apply error after desktop re-attach");
                                }
                            } else {
                                debug!(%err, "input event apply error");
                            }
                        }
                    }
                    InputCommand::UpdateBounds(new_bounds) => {
                        injector.update_bounds(new_bounds);
                    }
                }
            }
            // 通道关闭（会话断开/重连）时立即显式释放全部已按下修饰键与鼠标键，杜绝被控端卡键
            injector.release_all();
            debug!("input injector thread exiting; released all held keys and buttons");
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn capture_wake_signal_wakes_immediately_on_notify() {
        let sig = Arc::new(CaptureWakeSignal::new());
        let seen = sig.snapshot();
        let notifier = Arc::clone(&sig);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            notifier.notify();
        });
        let start = Instant::now();
        let woken = sig.wait_for(seen, Duration::from_millis(300));
        assert!(woken, "signal should wake early on notify");
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "wake took too long: {:?}",
            start.elapsed()
        );
    }
}
