//! 同进程多标签远控会话管理器（零子进程、1A 后台暂停与全局帧池回收）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use iroh::{Endpoint, EndpointAddr};
use meshdesk_media::freshness::FreshnessSlot;
use meshdesk_proto::{ControlMessage, CursorShapeKind, InputEvent};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::mpsc as tokio_mpsc;

use crate::console_tasks::RepaintHook;
use crate::render::frame_pool::{FrameBufferPool, VideoFrame};
use crate::state::actions::StateEffect;
use crate::state::session::{QualityPreset, SessionId, SessionTelemetry, ViewportScaleMode};

use super::file_worker::FileSessionManager;
use super::viewport_sync::{ViewportPoll, ViewportSyncTracker};
use super::worker::{RemoteWorkerConfig, spawn_remote_worker};

/// 后台会话推送给主 UI 线程的轻量状态事件（严格事件驱动，不携带大帧像素）。
#[derive(Debug, Clone)]
pub enum SessionEvent {
    StatusBanner {
        session_id: SessionId,
        message: String,
    },
    Telemetry {
        session_id: SessionId,
        telemetry: SessionTelemetry,
    },
    HostLocked {
        session_id: SessionId,
        locked: bool,
        message: String,
    },
    ChatMessage {
        session_id: SessionId,
        text: String,
    },
    CursorUpdate {
        session_id: SessionId,
        x_norm: f32,
        y_norm: f32,
        visible: bool,
        shape: CursorShapeKind,
    },
    Disconnected {
        session_id: SessionId,
        reason: String,
    },
}

/// 启动同进程远控会话所需的最小参数包。
#[derive(Debug, Clone)]
pub struct SessionLaunchParams {
    pub addr: EndpointAddr,
    pub access_token: Option<String>,
    pub max_width: u16,
    pub fps: u8,
    pub bitrate_kbps: u32,
    pub monitor_index: usize,
    pub view_only: bool,
    pub codec_backend: Option<String>,
}

struct ActiveRemoteHandle {
    stop_flag: Arc<AtomicBool>,
    video_paused: Arc<AtomicBool>,
    muted_flag: Arc<AtomicBool>,
    clipboard_enabled: Arc<AtomicBool>,
    prio_tx: tokio_mpsc::Sender<ControlMessage>,
    ctrl_tx: tokio_mpsc::Sender<ControlMessage>,
    latest_frame: Arc<FreshnessSlot<VideoFrame>>,
    viewport_sync: ViewportSyncTracker,
}

/// 统一管理所有打开中的远控会话与文件传输会话，共享唯一 `iroh::Endpoint` 与全局 `FrameBufferPool`。
pub struct SessionManager {
    endpoint: Endpoint,
    rt_handle: TokioHandle,
    frame_pool: Arc<FrameBufferPool>,
    repaint: RepaintHook,
    ev_tx: std_mpsc::Sender<SessionEvent>,
    ev_rx: std_mpsc::Receiver<SessionEvent>,
    actives: HashMap<SessionId, ActiveRemoteHandle>,
    pub files: FileSessionManager,
}

impl SessionManager {
    pub fn new(endpoint: Endpoint, rt_handle: TokioHandle, repaint: RepaintHook) -> Self {
        let (ev_tx, ev_rx) = std_mpsc::channel();
        let files = FileSessionManager::new(endpoint.clone(), rt_handle.clone(), Arc::clone(&repaint));
        Self {
            endpoint,
            rt_handle,
            // 全局最多缓存 3 块 4K 缓冲，全进程 RSS 上限恒定 ~95 MiB
            frame_pool: Arc::new(FrameBufferPool::new(3)),
            repaint,
            ev_tx,
            ev_rx,
            actives: HashMap::new(),
            files,
        }
    }

    pub fn active_count(&self) -> usize {
        self.actives.len()
    }

    pub fn cached_frame_buffers(&self) -> usize {
        self.frame_pool.cached_count()
    }

    /// 启动一条新的同进程远控会话（复用共享 `Endpoint` 与 `FrameBufferPool`）。
    pub fn start_remote(&mut self, session_id: SessionId, params: SessionLaunchParams) {
        self.close_session(session_id);

        let stop_flag = Arc::new(AtomicBool::new(false));
        let video_paused = Arc::new(AtomicBool::new(false));
        let muted_flag = Arc::new(AtomicBool::new(false));
        let clipboard_enabled = Arc::new(AtomicBool::new(true));
        let latest_frame = FreshnessSlot::<VideoFrame>::shared();
        let (prio_tx, prio_rx) = tokio_mpsc::channel::<ControlMessage>(64);
        let (ctrl_tx, ctrl_rx) = tokio_mpsc::channel::<ControlMessage>(256);

        spawn_remote_worker(RemoteWorkerConfig {
            session_id,
            endpoint: self.endpoint.clone(),
            rt_handle: self.rt_handle.clone(),
            params,
            stop_flag: Arc::clone(&stop_flag),
            video_paused: Arc::clone(&video_paused),
            muted_flag: Arc::clone(&muted_flag),
            clipboard_enabled: Arc::clone(&clipboard_enabled),
            frame_pool: Arc::clone(&self.frame_pool),
            latest_frame: Arc::clone(&latest_frame),
            prio_tx: prio_tx.clone(),
            prio_rx,
            ctrl_tx: ctrl_tx.clone(),
            ctrl_rx,
            ev_tx: self.ev_tx.clone(),
            repaint: Arc::clone(&self.repaint),
        });

        self.actives.insert(
            session_id,
            ActiveRemoteHandle {
                stop_flag,
                video_paused,
                muted_flag,
                clipboard_enabled,
                prio_tx,
                ctrl_tx,
                latest_frame,
                viewport_sync: ViewportSyncTracker::default(),
            },
        );
    }

    /// 从当前活跃会话的 `FreshnessSlot` 取走最新一帧（若无新帧返回 `None`，零拷贝）。
    pub fn take_latest_frame(&self, session_id: SessionId) -> Option<VideoFrame> {
        self.actives.get(&session_id)?.latest_frame.try_take()
    }

    /// 渲染上传完毕后将旧帧缓冲归还给全局共享池（零热路径分配）。
    pub fn recycle_frame(&self, frame: VideoFrame) {
        self.frame_pool.release(frame.data);
    }

    /// 发送键鼠输入事件（通过有界普通控制队列，不阻塞 UI 线程）。
    pub fn send_input(&self, session_id: SessionId, event: InputEvent) {
        if let Some(h) = self.actives.get(&session_id) {
            let _ = h.ctrl_tx.try_send(ControlMessage::Input(event));
        }
    }

    /// 按当前视口逻辑尺寸、DPI 与画质/缩放模式执行防抖动态 `SetViewport` 同步；
    /// 若仍在防抖窗口内则返回剩余等待时长供 UI 安排单次事件驱动唤醒。
    #[allow(clippy::too_many_arguments)]
    pub fn sync_viewport(
        &mut self,
        session_id: SessionId,
        logical_w: u16,
        logical_h: u16,
        scale_x100: u16,
        quality: QualityPreset,
        scale_mode: ViewportScaleMode,
        match_host_display: bool,
    ) -> Option<Duration> {
        let h = self.actives.get_mut(&session_id)?;
        match h.viewport_sync.poll(
            logical_w,
            logical_h,
            scale_x100,
            quality,
            scale_mode,
            match_host_display,
            Instant::now(),
        ) {
            ViewportPoll::Send(sig) => {
                let _ = h.prio_tx.try_send(ControlMessage::SetViewport {
                    logical_width: sig.logical_w,
                    logical_height: sig.logical_h,
                    scale_factor_x100: sig.scale_x100,
                    encode_max_width: sig.encode_max_width,
                    request_host_mode_match: sig.match_host_display,
                });
                None
            }
            ViewportPoll::Wait(wait) => Some(wait),
            ViewportPoll::Noop => None,
        }
    }

    /// 响应状态机产出的副作用指令（不含需要解析目标地址的 `StartRemoteSession`）。
    pub fn execute_effect(&mut self, effect: &StateEffect) {
        match effect {
            StateEffect::PauseSessionVideo(id) => {
                if let Some(h) = self.actives.get(id) {
                    h.video_paused.store(true, Ordering::Relaxed);
                    // 1A 策略：立即将暂存未渲染帧归还全局缓冲池
                    if let Some(stale) = h.latest_frame.try_take() {
                        self.frame_pool.release(stale.data);
                    }
                }
            }
            StateEffect::ResumeSessionVideo(id) => {
                if let Some(h) = self.actives.get(id) {
                    h.video_paused.store(false, Ordering::Relaxed);
                    let _ = h.prio_tx.try_send(ControlMessage::RequestKeyframe);
                }
            }
            StateEffect::CloseSession(id) => self.close_session(*id),
            StateEffect::ReleaseSessionInputs(id) => {
                if let Some(h) = self.actives.get(id) {
                    let _ = h.prio_tx.try_send(ControlMessage::Input(InputEvent::ReleaseAll));
                }
            }
            StateEffect::ApplySessionQuality {
                session_id,
                max_width,
            } => {
                if let Some(h) = self.actives.get(session_id) {
                    // Crisp (max_width == 0) 显式发送 3840 解除被控端编码宽度上限，兼容旧版被控端
                    let effective_w = if *max_width == 0 { 3840 } else { *max_width };
                    let _ = h.prio_tx.try_send(ControlMessage::SetViewport {
                        logical_width: 0,
                        logical_height: 0,
                        scale_factor_x100: 100,
                        encode_max_width: effective_w,
                        request_host_mode_match: false,
                    });
                }
            }
            StateEffect::ApplySessionMute { session_id, muted } => {
                if let Some(h) = self.actives.get(session_id) {
                    h.muted_flag.store(*muted, Ordering::Relaxed);
                }
            }
            StateEffect::ApplySessionClipboard { session_id, enabled } => {
                if let Some(h) = self.actives.get(session_id) {
                    h.clipboard_enabled.store(*enabled, Ordering::Relaxed);
                }
            }
            StateEffect::SwitchRemoteMonitor {
                session_id,
                monitor_index,
            } => {
                if let Some(h) = self.actives.get(session_id) {
                    let _ = h.prio_tx.try_send(ControlMessage::SwitchMonitor {
                        monitor_index: *monitor_index,
                    });
                }
            }
            StateEffect::RestoreHostDisplay(id) => {
                if let Some(h) = self.actives.get_mut(id) {
                    h.viewport_sync.reset();
                    let _ = h.prio_tx.try_send(ControlMessage::RestoreHostDisplay);
                }
            }
            StateEffect::SetVirtualDisplay {
                session_id,
                enabled,
                width,
                height,
                refresh_hz,
                exclusive,
            } => {
                if let Some(h) = self.actives.get_mut(session_id) {
                    h.viewport_sync.reset();
                    let _ = h.prio_tx.try_send(ControlMessage::SetVirtualDisplay {
                        enabled: *enabled,
                        width: *width,
                        height: *height,
                        refresh_hz: *refresh_hz,
                        exclusive: *exclusive,
                    });
                }
            }
            StateEffect::SetChromaMode { session_id, mode } => {
                if let Some(h) = self.actives.get(session_id) {
                    let _ = h.prio_tx.try_send(ControlMessage::SetChromaMode { mode: *mode });
                }
            }
            StateEffect::SendKeyframeRequest(id) => {
                if let Some(h) = self.actives.get(id) {
                    let _ = h.prio_tx.try_send(ControlMessage::RequestKeyframe);
                }
            }
            StateEffect::SendWakeHost(id) => {
                if let Some(h) = self.actives.get(id) {
                    let _ = h.prio_tx.try_send(ControlMessage::WakeHost);
                }
            }
            StateEffect::SendSas(id) => {
                if let Some(h) = self.actives.get(id) {
                    let _ = h.prio_tx.try_send(ControlMessage::SendSas);
                }
            }
            StateEffect::SendChatText { session_id, text } => {
                if let Some(h) = self.actives.get(session_id) {
                    let _ = h.ctrl_tx.try_send(ControlMessage::ChatText {
                        text: text.clone(),
                    });
                }
            }
            _ => {}
        }
    }

    /// 确定性关闭指定会话并释放关联帧缓冲；若已无活跃远控会话则触发全局池缩容。
    pub fn close_session(&mut self, session_id: SessionId) {
        if let Some(h) = self.actives.remove(&session_id) {
            h.stop_flag.store(true, Ordering::Relaxed);
            if let Some(stale) = h.latest_frame.try_take() {
                self.frame_pool.release(stale.data);
            }
        }
        if self.actives.is_empty() {
            let _ = self.frame_pool.shrink_unused();
        }
    }

    /// 排空后台推送的会话事件队列（由 UI `update()` 非阻塞调用）。
    pub fn drain_events(&self) -> Vec<SessionEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.ev_rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        for (_, h) in self.actives.drain() {
            h.stop_flag.store(true, Ordering::Relaxed);
        }
        let _ = self.frame_pool.shrink_unused();
    }
}
