//! 被控端服务（异步 QUIC）与原生桌面 UI（同步 egui）之间的事件驱动审批与双向聊天桥接。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::Duration;

use iroh::EndpointId;
use meshdesk_proto::ControlMessage;
use tokio::sync::{Notify, mpsc as tokio_mpsc, oneshot};

use super::HostRuntimeConfig;
use super::access_gate::{AccessDenial, AccessGate, VideoSessionPermit};

/// 交互式呼入连接审批的默认等待超时（30 秒未响应按 fail-closed 拒绝）。
pub const INCOMING_APPROVAL_TIMEOUT: Duration = Duration::from_secs(30);

/// 本机用户在交互式呼入弹窗中勾选的逐项会话授权结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostApprovalDecision {
    pub accepted: bool,
    pub allow_input: bool,
    pub allow_audio: bool,
    pub allow_file_transfer: bool,
    pub allow_clipboard: bool,
}

impl HostApprovalDecision {
    pub fn rejected() -> Self {
        Self {
            accepted: false,
            allow_input: false,
            allow_audio: false,
            allow_file_transfer: false,
            allow_clipboard: false,
        }
    }
}

/// 被控端服务推送给原生桌面 UI 的轻量事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostUiEvent {
    IncomingRequest {
        request_id: u64,
        peer_id: String,
        default_allow_input: bool,
        default_allow_audio: bool,
        default_allow_file_transfer: bool,
        default_allow_clipboard: bool,
    },
    SessionStarted {
        peer_id: String,
    },
    SessionEnded {
        peer_id: String,
    },
    ChatReceived {
        peer_id: String,
        text: String,
    },
}

struct ActiveIncomingHandle {
    peer_id: String,
    ctrl_tx: tokio_mpsc::Sender<ControlMessage>,
    kick_notify: Arc<Notify>,
}

struct HostUiBridgeInner {
    next_request_id: AtomicU64,
    ev_tx: std_mpsc::Sender<HostUiEvent>,
    ev_rx: Mutex<std_mpsc::Receiver<HostUiEvent>>,
    pending_approvals: Mutex<HashMap<u64, oneshot::Sender<HostApprovalDecision>>>,
    active_session: Mutex<Option<ActiveIncomingHandle>>,
    repaint: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// 跨线程安全的被控端 ↔ 桌面 UI 桥接器（零轮询：所有事件到达立即触发 `repaint`）。
#[derive(Clone)]
pub struct HostUiBridge {
    inner: Arc<HostUiBridgeInner>,
}

impl std::fmt::Debug for HostUiBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostUiBridge").finish()
    }
}

impl Default for HostUiBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl HostUiBridge {
    pub fn new() -> Self {
        let (ev_tx, ev_rx) = std_mpsc::channel();
        Self {
            inner: Arc::new(HostUiBridgeInner {
                next_request_id: AtomicU64::new(1),
                ev_tx,
                ev_rx: Mutex::new(ev_rx),
                pending_approvals: Mutex::new(HashMap::new()),
                active_session: Mutex::new(None),
                repaint: Mutex::new(None),
            }),
        }
    }

    pub fn set_repaint_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.inner.repaint.lock().unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    fn emit(&self, ev: HostUiEvent) {
        let _ = self.inner.ev_tx.send(ev);
        if let Some(cb) = self
            .inner
            .repaint
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            (cb)();
        }
    }

    pub fn drain_events(&self) -> Vec<HostUiEvent> {
        let rx = self.inner.ev_rx.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// 挂起当前呼入视频握手并向桌面 UI 弹出审批窗，超时或 UI 关闭时按 fail-closed 拒绝。
    pub async fn request_approval(
        &self,
        peer_id: String,
        snap: &HostRuntimeConfig,
        timeout: Duration,
    ) -> HostApprovalDecision {
        let request_id = self.inner.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.inner
            .pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request_id, tx);

        self.emit(HostUiEvent::IncomingRequest {
            request_id,
            peer_id,
            default_allow_input: snap.allow_input,
            default_allow_audio: snap.enable_audio,
            default_allow_file_transfer: snap.enable_file_transfer,
            default_allow_clipboard: snap.enable_clipboard,
        });

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(decision)) => decision,
            _ => {
                self.inner
                    .pending_approvals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&request_id);
                HostApprovalDecision::rejected()
            }
        }
    }

    /// 由桌面 UI 线程回传审批弹窗结果。
    pub fn resolve_approval(&self, request_id: u64, decision: HostApprovalDecision) -> bool {
        let tx = self
            .inner
            .pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&request_id);
        tx.is_some_and(|ch| ch.send(decision).is_ok())
    }

    pub fn register_active_session(
        &self,
        peer_id: String,
        ctrl_tx: tokio_mpsc::Sender<ControlMessage>,
        kick_notify: Arc<Notify>,
    ) {
        *self
            .inner
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(ActiveIncomingHandle {
            peer_id: peer_id.clone(),
            ctrl_tx,
            kick_notify,
        });
        self.emit(HostUiEvent::SessionStarted { peer_id });
    }

    pub fn unregister_active_session(&self, peer_id: &str) {
        let mut guard = self
            .inner
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|h| h.peer_id == peer_id) {
            *guard = None;
            drop(guard);
            self.emit(HostUiEvent::SessionEnded {
                peer_id: peer_id.to_string(),
            });
        }
    }

    pub fn notify_chat_received(&self, peer_id: String, text: String) {
        self.emit(HostUiEvent::ChatReceived { peer_id, text });
    }

    /// 从本机桌面 UI 向当前活跃主控端发送一条 `ChatText` 回复。
    pub fn send_host_chat(&self, text: String) -> bool {
        let guard = self
            .inner
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.as_ref().is_some_and(|h| {
            h.ctrl_tx
                .try_send(ControlMessage::ChatText { text })
                .is_ok()
        })
    }

    /// 本机用户一键断开当前正在接入的远控会话。
    pub fn disconnect_active_session(&self) -> bool {
        let guard = self
            .inner
            .active_session
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(h) = guard.as_ref() {
            h.kick_notify.notify_one();
            true
        } else {
            false
        }
    }
}

/// 统一视频会话鉴权入口：
/// 1) 优先走 `AccessGate::authorize_video_session`（带有效访问口令的无人值守直通）；
/// 2) 若远端未携带口令（空/None）且本机挂载了桌面 UI 桥接，则弹出交互式逐项授权确认弹窗；
/// 3) 若远端携带了错误口令则直接拒绝并计入防爆破限流，绝不弹窗骚扰本机用户。
pub(super) async fn authorize_or_prompt_video_session(
    gate: &AccessGate,
    ui_bridge: Option<&HostUiBridge>,
    peer_id: EndpointId,
    provided_token: Option<&str>,
) -> Result<VideoSessionPermit, String> {
    let preempt_wait = super::session_guard::SAME_PEER_PREEMPT_WAIT;
    let token_empty = provided_token.map(str::trim).unwrap_or("").is_empty();
    match gate
        .authorize_video_session_async(peer_id, provided_token, preempt_wait)
        .await
    {
        Ok(permit) => Ok(permit),
        Err(AccessDenial::InvalidToken) if token_empty => {
            let Some(bridge) = ui_bridge else {
                return Err(AccessDenial::InvalidToken.message().to_string());
            };
            let mut snap = gate.check_peer(peer_id).map_err(|d| d.message().to_string())?;
            let decision = bridge
                .request_approval(peer_id.to_string(), &snap, INCOMING_APPROVAL_TIMEOUT)
                .await;
            if !decision.accepted {
                return Err("被控端用户已拒绝连接请求或审批超时".to_string());
            }
            snap.allow_input = decision.allow_input;
            snap.enable_audio = decision.allow_audio;
            snap.enable_file_transfer = decision.allow_file_transfer;
            snap.enable_clipboard = decision.allow_clipboard;
            gate.authorize_approved_video_session_async(peer_id, snap, preempt_wait)
                .await
                .map_err(|d| d.message().to_string())
        }
        Err(denial) => Err(denial.message().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use super::*;

    fn sample_cfg() -> HostRuntimeConfig {
        HostRuntimeConfig {
            allow_peers: Arc::new(HashSet::new()),
            access_token: Some(Arc::new("secret".to_string())),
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
        }
    }

    #[tokio::test]
    async fn approval_roundtrip_and_timeout_fail_closed() {
        let bridge = HostUiBridge::new();
        let cfg = sample_cfg();

        let b2 = bridge.clone();
        let waiter = tokio::spawn(async move {
            b2.request_approval("peer-alpha".to_string(), &cfg, Duration::from_secs(2))
                .await
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        let events = bridge.drain_events();
        assert_eq!(events.len(), 1);
        let req_id = match &events[0] {
            HostUiEvent::IncomingRequest {
                request_id,
                peer_id,
                default_allow_input,
                default_allow_audio,
                ..
            } => {
                assert_eq!(peer_id, "peer-alpha");
                assert!(*default_allow_input);
                assert!(!*default_allow_audio);
                *request_id
            }
            other => panic!("unexpected event: {other:?}"),
        };

        assert!(bridge.resolve_approval(
            req_id,
            HostApprovalDecision {
                accepted: true,
                allow_input: false,
                allow_audio: true,
                allow_file_transfer: false,
                allow_clipboard: true,
            }
        ));
        let dec = waiter.await.unwrap();
        assert!(dec.accepted && !dec.allow_input && dec.allow_audio && dec.allow_clipboard);

        // 超时默认 fail-closed 拒绝
        let timed_out = bridge
            .request_approval("peer-timeout".to_string(), &sample_cfg(), Duration::from_millis(20))
            .await;
        assert!(!timed_out.accepted);
    }

    #[tokio::test]
    async fn active_session_chat_and_kick_roundtrip() {
        let bridge = HostUiBridge::new();
        let (tx, mut rx) = tokio_mpsc::channel(8);
        let kick = Arc::new(Notify::new());
        bridge.register_active_session("peer-ctrl".to_string(), tx, Arc::clone(&kick));

        assert!(bridge.send_host_chat("已收到，请操作".to_string()));
        match rx.recv().await {
            Some(ControlMessage::ChatText { text }) => assert_eq!(text, "已收到，请操作"),
            other => panic!("unexpected msg: {other:?}"),
        }

        let kicked = tokio::spawn(async move { kick.notified().await });
        assert!(bridge.disconnect_active_session());
        tokio::time::timeout(Duration::from_millis(200), kicked)
            .await
            .expect("kick notify should fire")
            .unwrap();

        bridge.unregister_active_session("peer-ctrl");
        assert!(!bridge.send_host_chat("after-end".to_string()));
    }
}
