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

/// 统一视频会话鉴权入口（完整实现无人值守 × 访问口令 × 白名单 × 桌面审批真值表）：
/// 1) 非白名单节点始终直接拒绝；
/// 2) `unattended_access == true` 时：
///    - 携带口令且配置了访问口令 → 校验口令（错误直接拒绝并限流，绝不弹窗骚扰）；
///    - 属于信任白名单且未携带口令 → 免审批无人值守直连；
///    - 既无有效口令又不属于白名单（含空口令 + 空白名单）→ fail-closed，不免审批，回退桌面弹窗（无 UI 时拒绝）；
/// 3) `unattended_access == false` 时：严禁免审批直连，必须走本机人工审批弹窗（无 UI 时直接拒绝）。
pub(super) async fn authorize_or_prompt_video_session(
    gate: &AccessGate,
    ui_bridge: Option<&HostUiBridge>,
    peer_id: EndpointId,
    provided_token: Option<&str>,
) -> Result<VideoSessionPermit, String> {
    let preempt_wait = super::session_guard::SAME_PEER_PREEMPT_WAIT;
    let mut snap = gate.check_peer(peer_id).map_err(|d| d.message().to_string())?;
    let has_token_cfg = snap.access_token.as_deref().is_some_and(|t| !t.is_empty());
    let is_allowlisted = !snap.allow_peers.is_empty() && snap.allow_peers.contains(&peer_id);
    let token_empty = provided_token.map(str::trim).unwrap_or("").is_empty();

    if snap.unattended_access {
        if has_token_cfg && !token_empty {
            return gate
                .authorize_video_session_async(peer_id, provided_token, preempt_wait)
                .await
                .map_err(|d| d.message().to_string());
        }
        if is_allowlisted && (token_empty || !has_token_cfg) {
            return gate
                .authorize_approved_video_session_async(peer_id, snap, preempt_wait)
                .await
                .map_err(|d| d.message().to_string());
        }
    }

    let Some(bridge) = ui_bridge else {
        return Err(if !snap.unattended_access {
            "被控端未开启无人值守模式且当前无桌面交互界面，无法审批连接".to_string()
        } else if !has_token_cfg && !is_allowlisted {
            "无人值守模式需要配置固定访问口令或信任白名单，已拒绝无鉴权直连".to_string()
        } else {
            AccessDenial::InvalidToken.message().to_string()
        });
    };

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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::RwLock;

    use iroh::SecretKey;

    use super::*;

    fn peer(seed: u8) -> EndpointId {
        SecretKey::from_bytes(&[seed; 32]).public()
    }

    fn sample_cfg() -> HostRuntimeConfig {
        HostRuntimeConfig {
            unattended_access: true,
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

    fn spawn_auto_approve(bridge: HostUiBridge, allow_file: bool) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            for _ in 0..50 {
                for ev in bridge.drain_events() {
                    if let HostUiEvent::IncomingRequest { request_id, .. } = ev {
                        bridge.resolve_approval(
                            request_id,
                            HostApprovalDecision {
                                accepted: true,
                                allow_input: true,
                                allow_audio: false,
                                allow_file_transfer: allow_file,
                                allow_clipboard: true,
                            },
                        );
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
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

    #[tokio::test]
    async fn unattended_truth_table_covers_token_allowlist_and_headless_fail_closed() {
        let p_trusted = peer(41);
        let p_other = peer(42);

        // 1) unattended=true + 正确口令 + 无 UI (锁屏/后台服务) => 免审批直连成功
        let gate_tok = AccessGate::new(Arc::new(RwLock::new(sample_cfg())));
        let permit = authorize_or_prompt_video_session(&gate_tok, None, p_other, Some("secret"))
            .await
            .expect("unattended with valid token must succeed headless");
        drop(permit);

        // 2) unattended=true + 错误口令 + 有 UI => 直接拒绝，绝不弹窗
        let bridge = HostUiBridge::new();
        let err = authorize_or_prompt_video_session(&gate_tok, Some(&bridge), p_other, Some("bad"))
            .await
            .expect_err("wrong token must be rejected without prompt");
        assert!(err.contains("invalid or missing access token"));
        assert!(bridge.drain_events().is_empty());

        // 3) unattended=true + 白名单命中 + 无口令 + 无 UI => 免审批直连成功（A1: 二选一）
        let mut cfg_allow = sample_cfg();
        cfg_allow.allow_peers = Arc::new(HashSet::from([p_trusted]));
        let gate_allow = AccessGate::new(Arc::new(RwLock::new(cfg_allow)));
        let permit_allow = authorize_or_prompt_video_session(&gate_allow, None, p_trusted, None)
            .await
            .expect("allowlisted peer must connect headless without token");
        drop(permit_allow);
        assert!(
            authorize_or_prompt_video_session(&gate_allow, None, p_other, Some("secret"))
                .await
                .is_err(),
            "non-allowlisted peer must always be rejected"
        );

        // 4) unattended=true + 无口令 + 空白名单 + 无 UI => fail-closed 拒绝无鉴权直连
        let mut cfg_open = sample_cfg();
        cfg_open.access_token = None;
        let gate_open = AccessGate::new(Arc::new(RwLock::new(cfg_open)));
        let err_open = authorize_or_prompt_video_session(&gate_open, None, p_other, None)
            .await
            .expect_err("open unattended host must fail closed without UI");
        assert!(err_open.contains("固定访问口令或信任白名单"));

        // 5) unattended=false + 即使有正确口令与白名单：无 UI 必须拒绝；有 UI 必须走人工审批
        let mut cfg_attended = sample_cfg();
        cfg_attended.unattended_access = false;
        cfg_attended.allow_peers = Arc::new(HashSet::from([p_trusted]));
        let gate_attended = AccessGate::new(Arc::new(RwLock::new(cfg_attended)));
        let err_headless =
            authorize_or_prompt_video_session(&gate_attended, None, p_trusted, Some("secret"))
                .await
                .expect_err("attended mode must reject headless even with token + allowlist");
        assert!(err_headless.contains("未开启无人值守"));

        let bridge_attended = HostUiBridge::new();
        let approver = spawn_auto_approve(bridge_attended.clone(), true);
        let permit_approved = authorize_or_prompt_video_session(
            &gate_attended,
            Some(&bridge_attended),
            p_trusted,
            Some("secret"),
        )
        .await
        .expect("attended mode with UI approval must succeed");
        approver.await.unwrap();

        // 6) 人工审批会话期间，文件传输自动继承会话文件权限（无口令也可操作），会话结束后自动撤销
        assert!(gate_attended.authorize_file_op(p_trusted, None, false).is_ok());
        drop(permit_approved);
        assert!(gate_attended.authorize_file_op(p_trusted, None, false).is_err());
    }
}
