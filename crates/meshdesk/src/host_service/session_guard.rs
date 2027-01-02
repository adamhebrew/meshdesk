//! 被控端远控会话生命周期守卫（统一联动连接断开、管线死亡、同端抢占、用户踢出与静默失联看门狗）。

use std::fmt::Display;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use meshdesk_proto::ControlMessage;
use tokio::sync::{Notify, watch};

/// 被控端控制流静默失联看门狗默认超时（控制端每 1 秒上报 `StreamFeedback`，15 秒无任何控制帧即回收僵尸锁）。
pub const DEFAULT_CONTROL_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// 同一控制端（相同 `peer_id`）重连抢占旧会话时的最大等待释放窗口。
pub const SAME_PEER_PREEMPT_WAIT: Duration = Duration::from_millis(1500);

/// 后台采图/编码/发送管线向 `SessionHandler` 推送致命退出原因的无锁通知句柄。
#[derive(Debug, Clone)]
pub struct PipelineExitSignal {
    tx: watch::Sender<Option<String>>,
}

/// `SessionHandler` 侧监听后台管线死亡事件的异步接收端。
#[derive(Debug)]
pub struct PipelineExitWatcher {
    rx: watch::Receiver<Option<String>>,
}

pub fn pipeline_exit_channel() -> (PipelineExitSignal, PipelineExitWatcher) {
    let (tx, rx) = watch::channel(None);
    (PipelineExitSignal { tx }, PipelineExitWatcher { rx })
}

impl PipelineExitSignal {
    /// 幂等发布首个致命错误原因，立即唤醒 `SessionHandler::accept`。
    pub fn notify_fatal(&self, reason: impl Into<String>) {
        let msg = reason.into();
        self.tx.send_if_modified(|slot| {
            if slot.is_none() {
                *slot = Some(msg);
                true
            } else {
                false
            }
        });
    }
}

impl PipelineExitWatcher {
    /// 异步等待管线发布致命退出原因；若所有发送端提前消失则返回默认错误。
    pub async fn wait_fatal(&mut self) -> String {
        loop {
            if let Some(reason) = self.rx.borrow().clone() {
                return reason;
            }
            if self.rx.changed().await.is_err() {
                return self
                    .rx
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| "被控端视频管线意外退出".to_string());
            }
        }
    }
}

/// 线程异常退出/panic 兜底守卫：若线程在 `stop_flag == false` 时退出，自动唤醒会话终止并回报原因。
pub struct PanicExitGuard {
    stop_flag: Arc<AtomicBool>,
    exit_signal: PipelineExitSignal,
    label: &'static str,
}

impl PanicExitGuard {
    pub fn new(
        stop_flag: Arc<AtomicBool>,
        exit_signal: PipelineExitSignal,
        label: &'static str,
    ) -> Self {
        Self {
            stop_flag,
            exit_signal,
            label,
        }
    }
}

impl Drop for PanicExitGuard {
    fn drop(&mut self) {
        if !self.stop_flag.load(Ordering::Relaxed) {
            self.stop_flag.store(true, Ordering::Relaxed);
            self.exit_signal
                .notify_fatal(format!("{}异常退出，已终止远控会话", self.label));
        }
    }
}

/// 被控端会话退出的精确原因分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTermination {
    RemoteClosed,
    ControlReadError(String),
    ConnectionClosed(String),
    HostUserKicked,
    PreemptedBySamePeer,
    PipelineFatal(String),
    IdleWatchdogTimeout(Duration),
}

impl SessionTermination {
    /// 返回需要通过控制流回传给控制端的真实原因（若连接尚未彻底断开）。
    pub fn client_notice(&self) -> Option<String> {
        match self {
            Self::HostUserKicked => Some("被控端用户已主动断开远控会话".to_string()),
            Self::PreemptedBySamePeer => Some("同一控制端已发起新连接，旧会话已自动释放".to_string()),
            Self::PipelineFatal(reason) => Some(reason.clone()),
            Self::IdleWatchdogTimeout(_) => Some("控制端心跳超时，被控端已自动回收会话".to_string()),
            Self::RemoteClosed | Self::ControlReadError(_) | Self::ConnectionClosed(_) => None,
        }
    }

    pub fn should_wait_flush(&self) -> bool {
        self.client_notice().is_some()
    }
}

async fn wait_optional_notify(notify: Option<&Notify>) {
    match notify {
        Some(n) => n.notified().await,
        None => std::future::pending::<()>().await,
    }
}

async fn wait_optional_fatal(watcher: Option<&mut PipelineExitWatcher>) -> String {
    match watcher {
        Some(w) => w.wait_fatal().await,
        None => std::future::pending::<String>().await,
    }
}

/// 统一事件驱动等待下一条控制帧或任意会话终止信号，杜绝阻塞卡死导致 `VideoSessionPermit` 泄漏。
pub async fn wait_control_or_terminate<E, RFut, CFut>(
    read_fut: RFut,
    closed_fut: CFut,
    kick_notify: &Notify,
    preempt_notify: Option<&Notify>,
    pipeline_exit: Option<&mut PipelineExitWatcher>,
    idle_timeout: Duration,
) -> Result<ControlMessage, SessionTermination>
where
    E: Display,
    RFut: Future<Output = Result<Option<ControlMessage>, E>>,
    CFut: Future<Output = String>,
{
    tokio::select! {
        biased;
        _ = kick_notify.notified() => Err(SessionTermination::HostUserKicked),
        _ = wait_optional_notify(preempt_notify) => Err(SessionTermination::PreemptedBySamePeer),
        reason = wait_optional_fatal(pipeline_exit) => Err(SessionTermination::PipelineFatal(reason)),
        close_reason = closed_fut => Err(SessionTermination::ConnectionClosed(close_reason)),
        _ = tokio::time::sleep(idle_timeout) => Err(SessionTermination::IdleWatchdogTimeout(idle_timeout)),
        res = read_fut => match res {
            Ok(Some(msg)) => Ok(msg),
            Ok(None) => Err(SessionTermination::RemoteClosed),
            Err(err) => Err(SessionTermination::ControlReadError(err.to_string())),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::RwLock;
    use std::time::Instant;

    use iroh::SecretKey;

    use super::*;
    use crate::host_service::HostRuntimeConfig;
    use crate::host_service::access_gate::AccessGate;

    fn test_gate() -> AccessGate {
        let cfg = HostRuntimeConfig {
            unattended_access: true,
            allow_peers: Arc::new(HashSet::new()),
            access_token: Some(Arc::new("pass".to_string())),
            transfer_dir: Arc::new(PathBuf::from("/tmp")),
            enable_file_transfer: true,
            max_upload_file_mb: 100,
            max_transfer_dir_mb: 1024,
            allow_input: true,
            enable_clipboard: true,
            enable_audio: false,
            default_monitor: 0,
            default_bitrate_kbps: 4000,
            codec_backend: None,
        };
        AccessGate::new(Arc::new(RwLock::new(cfg)))
    }

    #[tokio::test]
    async fn pipeline_fatal_exit_wakes_guard_under_500ms_and_releases_permit() {
        let gate = test_gate();
        let peer = SecretKey::from_bytes(&[21u8; 32]).public();
        let permit = gate
            .authorize_video_session_async(peer, Some("pass"), SAME_PEER_PREEMPT_WAIT)
            .await
            .expect("first permit");
        let preempt = permit.preempt_notify();
        let kick = Notify::new();
        let (exit_sig, mut exit_watch) = pipeline_exit_channel();

        let started = Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            exit_sig.notify_fatal("被控端 H.264 编码器初始化失败：模拟故障");
        });

        let term = wait_control_or_terminate(
            std::future::pending::<Result<Option<ControlMessage>, std::io::Error>>(),
            std::future::pending::<String>(),
            &kick,
            Some(preempt.as_ref()),
            Some(&mut exit_watch),
            Duration::from_secs(15),
        )
        .await
        .expect_err("must terminate on pipeline fatal");

        // 模拟 SessionHandler：收到退出信号后立即释放 permit，再做连接清理
        drop(permit);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "termination took {:?}",
            started.elapsed()
        );
        assert_eq!(
            term,
            SessionTermination::PipelineFatal("被控端 H.264 编码器初始化失败：模拟故障".to_string())
        );
        assert!(term.client_notice().unwrap().contains("编码器初始化失败"));

        // 并发槽位已立即归还，新会话可立刻接入
        let next = gate
            .authorize_video_session_async(peer, Some("pass"), SAME_PEER_PREEMPT_WAIT)
            .await;
        assert!(next.is_ok(), "permit must be released immediately after fatal exit");
    }

    #[tokio::test]
    async fn idle_watchdog_terminates_silent_session_and_releases_permit() {
        let gate = test_gate();
        let peer = SecretKey::from_bytes(&[22u8; 32]).public();
        let permit = gate
            .authorize_video_session_async(peer, Some("pass"), SAME_PEER_PREEMPT_WAIT)
            .await
            .expect("permit");
        let kick = Notify::new();
        let (_exit_sig, mut exit_watch) = pipeline_exit_channel();

        let started = Instant::now();
        let term = wait_control_or_terminate(
            std::future::pending::<Result<Option<ControlMessage>, std::io::Error>>(),
            std::future::pending::<String>(),
            &kick,
            None,
            Some(&mut exit_watch),
            Duration::from_millis(120),
        )
        .await
        .expect_err("silent peer must hit idle watchdog");

        drop(permit);
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(
            term,
            SessionTermination::IdleWatchdogTimeout(Duration::from_millis(120))
        );
        assert!(
            gate.authorize_video_session_async(peer, Some("pass"), SAME_PEER_PREEMPT_WAIT)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn panic_exit_guard_notifies_fatal_when_thread_panics() {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (exit_sig, mut exit_watch) = pipeline_exit_channel();
        let s = Arc::clone(&stop_flag);
        let handle = std::thread::spawn(move || {
            let _guard = PanicExitGuard::new(s, exit_sig, "被控端采图线程");
            panic!("simulated capture panic");
        });
        let _ = handle.join();

        let reason = tokio::time::timeout(Duration::from_millis(300), exit_watch.wait_fatal())
            .await
            .expect("panic guard must notify immediately");
        assert!(reason.contains("被控端采图线程"));
        assert!(stop_flag.load(Ordering::Relaxed));
    }
}
