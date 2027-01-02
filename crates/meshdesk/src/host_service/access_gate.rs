use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use iroh::EndpointId;
use meshdesk_proto::constant_time_eq;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use super::HostRuntimeConfig;

/// 严格限制同时推流的远控桌面会话数（防止多端并发采图编码打满 CPU 与内存）。
pub const MAX_CONCURRENT_VIDEO_SESSIONS: usize = 1;
/// 严格限制同时进行的文件上传连接数（防止并发写盘打满 I/O 与内存）。
pub const MAX_CONCURRENT_FILE_SESSIONS: usize = 2;

/// 滑动时间窗内允许的最大连续口令错误次数（达到后触发临时锁定）。
pub const MAX_FAILED_AUTH_ATTEMPTS: u32 = 5;
/// 口令错误计数滑动窗口（60 秒）。
const AUTH_FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// 触发防爆破锁定后的冷却时长（5 分钟）。
const AUTH_LOCKOUT_DURATION: Duration = Duration::from_secs(300);
/// 失败追踪表最大容量（防止攻击者伪造海量随机 Ed25519 EndpointId 引发内存 DoS）。
const MAX_TRACKED_AUTH_PEERS: usize = 4096;

/// 被控端接入拒绝原因（用于区分连接层拒绝与协议层错误回包）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessDenial {
    PeerNotAllowed,
    FeatureDisabled(&'static str),
    InvalidToken,
    RateLimited,
    ConcurrencyLimitReached(&'static str),
}

impl AccessDenial {
    pub fn message(&self) -> &'static str {
        match self {
            Self::PeerNotAllowed => "peer not in allowlist",
            Self::FeatureDisabled(msg) => msg,
            Self::InvalidToken => "invalid or missing access token",
            Self::RateLimited => "too many invalid access token attempts; temporarily locked out",
            Self::ConcurrencyLimitReached(msg) => msg,
        }
    }
}

#[derive(Debug, Clone)]
struct AuthFailureRecord {
    window_start: Instant,
    last_seen: Instant,
    failures: u32,
    locked_until: Option<Instant>,
}

#[derive(Debug, Default)]
struct AuthRateLimiter {
    records: HashMap<EndpointId, AuthFailureRecord>,
}

impl AuthRateLimiter {
    fn is_locked(&mut self, peer_id: EndpointId, now: Instant) -> bool {
        if let Some(rec) = self.records.get(&peer_id)
            && let Some(until) = rec.locked_until
        {
            if now < until {
                return true;
            }
            self.records.remove(&peer_id);
        }
        false
    }

    fn record_failure(&mut self, peer_id: EndpointId, now: Instant) -> bool {
        self.evict_if_full(peer_id, now);
        let entry = self
            .records
            .entry(peer_id)
            .or_insert_with(|| AuthFailureRecord {
                window_start: now,
                last_seen: now,
                failures: 0,
                locked_until: None,
            });

        if now.duration_since(entry.window_start) > AUTH_FAILURE_WINDOW {
            entry.window_start = now;
            entry.failures = 0;
            entry.locked_until = None;
        }
        entry.last_seen = now;
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= MAX_FAILED_AUTH_ATTEMPTS {
            entry.locked_until = Some(now + AUTH_LOCKOUT_DURATION);
            return true;
        }
        false
    }

    fn record_success(&mut self, peer_id: EndpointId) {
        self.records.remove(&peer_id);
    }

    fn evict_if_full(&mut self, incoming: EndpointId, now: Instant) {
        if self.records.len() < MAX_TRACKED_AUTH_PEERS || self.records.contains_key(&incoming) {
            return;
        }
        self.records.retain(|_, rec| {
            let locked = rec.locked_until.is_some_and(|u| now < u);
            let active_window = now.duration_since(rec.window_start) <= AUTH_FAILURE_WINDOW;
            locked || active_window
        });
        if self.records.len() >= MAX_TRACKED_AUTH_PEERS
            && let Some((&oldest_peer, _)) = self
                .records
                .iter()
                .min_by_key(|(_, rec)| rec.last_seen)
        {
            self.records.remove(&oldest_peer);
        }
    }
}

#[derive(Debug)]
struct ActiveVideoSlot {
    session_id: u64,
    peer_id: EndpointId,
    allow_file_transfer: bool,
    allow_audio: bool,
    preempt_notify: Arc<Notify>,
}

/// 视频会话并发许可（RAII：`Drop` 时自动清空活跃槽位并归还并发信号量）。
#[derive(Debug)]
pub struct VideoSessionPermit {
    pub config: HostRuntimeConfig,
    session_id: u64,
    preempt_notify: Arc<Notify>,
    active_video_slot: Arc<Mutex<Option<ActiveVideoSlot>>>,
    _permit: OwnedSemaphorePermit,
}

impl VideoSessionPermit {
    /// 当同一 `peer_id` 发起重连抢占时触发的即时唤醒信号。
    pub fn preempt_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.preempt_notify)
    }
}

impl Drop for VideoSessionPermit {
    fn drop(&mut self) {
        let mut slot = self.active_video_slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|active| active.session_id == self.session_id) {
            *slot = None;
        }
    }
}

/// 文件操作授权许可（上传操作附带 RAII 并发槽位）。
#[derive(Debug)]
pub struct FileOpPermit {
    pub config: HostRuntimeConfig,
    _upload_permit: Option<OwnedSemaphorePermit>,
}

/// 被控端统一访问控制与并发配额门禁（收敛白名单、访问口令、防爆破锁定、功能开关与并发槽位）。
#[derive(Debug, Clone)]
pub struct AccessGate {
    cfg: Arc<RwLock<HostRuntimeConfig>>,
    video_sem: Arc<Semaphore>,
    active_video_slot: Arc<Mutex<Option<ActiveVideoSlot>>>,
    next_video_session_id: Arc<AtomicU64>,
    file_upload_sem: Arc<Semaphore>,
    auth_limiter: Arc<Mutex<AuthRateLimiter>>,
}

impl AccessGate {
    pub fn new(cfg: Arc<RwLock<HostRuntimeConfig>>) -> Self {
        Self {
            cfg,
            video_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_VIDEO_SESSIONS)),
            active_video_slot: Arc::new(Mutex::new(None)),
            next_video_session_id: Arc::new(AtomicU64::new(1)),
            file_upload_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_FILE_SESSIONS)),
            auth_limiter: Arc::new(Mutex::new(AuthRateLimiter::default())),
        }
    }

    pub fn snapshot(&self) -> HostRuntimeConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 校验来源节点是否在白名单内（白名单为空表示不限制来源节点）。
    pub fn check_peer(&self, peer_id: EndpointId) -> Result<HostRuntimeConfig, AccessDenial> {
        let snap = self.snapshot();
        if !snap.allow_peers.is_empty() && !snap.allow_peers.contains(&peer_id) {
            return Err(AccessDenial::PeerNotAllowed);
        }
        Ok(snap)
    }

    fn verify_token_with_rate_limit(&self, peer_id: EndpointId, expected: Option<&str>, provided: Option<&str>) -> Result<(), AccessDenial> {
        let now = Instant::now();
        let mut limiter = self.auth_limiter.lock().unwrap_or_else(|e| e.into_inner());
        if limiter.is_locked(peer_id, now) { return Err(AccessDenial::RateLimited); }
        if verify_access_token(expected, provided) {
            limiter.record_success(peer_id);
            Ok(())
        } else if limiter.record_failure(peer_id, now) {
            Err(AccessDenial::RateLimited)
        } else {
            Err(AccessDenial::InvalidToken)
        }
    }

    fn register_video_permit(&self, peer_id: EndpointId, config: HostRuntimeConfig, permit: OwnedSemaphorePermit) -> VideoSessionPermit {
        let session_id = self.next_video_session_id.fetch_add(1, Ordering::Relaxed);
        let preempt_notify = Arc::new(Notify::new());
        *self.active_video_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveVideoSlot {
            session_id,
            peer_id,
            allow_file_transfer: config.enable_file_transfer,
            allow_audio: config.enable_audio,
            preempt_notify: Arc::clone(&preempt_notify),
        });
        VideoSessionPermit {
            config,
            session_id,
            preempt_notify,
            active_video_slot: Arc::clone(&self.active_video_slot),
            _permit: permit,
        }
    }

    fn active_session_grants(&self, peer_id: EndpointId) -> Option<(bool, bool)> {
        self.active_video_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|slot| slot.peer_id == peer_id)
            .map(|slot| (slot.allow_file_transfer, slot.allow_audio))
    }

    async fn acquire_video_permit_with_preemption(&self, peer_id: EndpointId, config: HostRuntimeConfig, preempt_wait: Duration) -> Result<VideoSessionPermit, AccessDenial> {
        if let Ok(permit) = Arc::clone(&self.video_sem).try_acquire_owned() {
            return Ok(self.register_video_permit(peer_id, config, permit));
        }
        let same_peer_notify = self
            .active_video_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|active| active.peer_id == peer_id)
            .map(|active| Arc::clone(&active.preempt_notify));
        let Some(notify) = same_peer_notify else {
            return Err(AccessDenial::ConcurrencyLimitReached("被控端已有其他控制端正在进行远控会话，请稍后再试"));
        };
        notify.notify_one();
        match tokio::time::timeout(preempt_wait, Arc::clone(&self.video_sem).acquire_owned()).await {
            Ok(Ok(permit)) => Ok(self.register_video_permit(peer_id, config, permit)),
            _ => Err(AccessDenial::ConcurrencyLimitReached("被控端旧会话正在清理释放，请稍后重试")),
        }
    }

    /// 异步校验视频会话接入权限：相同 `peer_id` 自动顶掉旧会话并接管；不同 `peer_id` 直接拒绝。
    pub async fn authorize_video_session_async(&self, peer_id: EndpointId, provided_token: Option<&str>, preempt_wait: Duration) -> Result<VideoSessionPermit, AccessDenial> {
        let snap = self.check_peer(peer_id)?;
        self.verify_token_with_rate_limit(peer_id, snap.access_token.as_deref().map(String::as_str), provided_token)?;
        self.acquire_video_permit_with_preemption(peer_id, snap, preempt_wait).await
    }

    /// 异步授予人工审批通过的视频会话许可（同样支持同 `peer_id` 自动抢占旧会话）。
    pub async fn authorize_approved_video_session_async(&self, peer_id: EndpointId, mut snap: HostRuntimeConfig, preempt_wait: Duration) -> Result<VideoSessionPermit, AccessDenial> {
        let _ = self.check_peer(peer_id)?;
        snap.access_token = None;
        self.acquire_video_permit_with_preemption(peer_id, snap, preempt_wait).await
    }

    /// 同步校验视频会话接入权限并占用 1 路并发视频槽位（不等待同端抢占）。
    #[cfg(test)]
    pub fn authorize_video_session(&self, peer_id: EndpointId, provided_token: Option<&str>) -> Result<VideoSessionPermit, AccessDenial> {
        let snap = self.check_peer(peer_id)?;
        self.verify_token_with_rate_limit(peer_id, snap.access_token.as_deref().map(String::as_str), provided_token)?;
        let permit = Arc::clone(&self.video_sem).try_acquire_owned().map_err(|_| {
            AccessDenial::ConcurrencyLimitReached("被控端已有活跃远控会话（已限制最大并发为 1 以保护 CPU 与内存）")
        })?;
        Ok(self.register_video_permit(peer_id, snap, permit))
    }

    /// 校验文件传输权限：活跃远控会话优先继承会话内审批结果；独立文件连接需开启无人值守且通过白名单/口令鉴权。
    pub fn authorize_file_op(&self, peer_id: EndpointId, provided_token: Option<&str>, is_push: bool) -> Result<FileOpPermit, AccessDenial> {
        let snap = self.check_peer(peer_id)?;
        let token_empty = provided_token.map(str::trim).unwrap_or("").is_empty();
        if let Some((allow_file, _)) = self.active_session_grants(peer_id) {
            if !allow_file {
                return Err(AccessDenial::FeatureDisabled("当前远控会话未授权文件传输"));
            }
        } else {
            if !snap.enable_file_transfer {
                return Err(AccessDenial::FeatureDisabled("file transfer is disabled on host"));
            }
            if !snap.unattended_access {
                return Err(AccessDenial::FeatureDisabled("被控端未开启无人值守模式，请先建立远控会话后再传输文件"));
            }
            let is_allowlisted = !snap.allow_peers.is_empty() && snap.allow_peers.contains(&peer_id);
            if !(is_allowlisted && token_empty) {
                self.verify_token_with_rate_limit(peer_id, snap.access_token.as_deref().map(String::as_str), provided_token)?;
            }
        }
        let upload_permit = if is_push {
            Some(Arc::clone(&self.file_upload_sem).try_acquire_owned().map_err(|_| {
                AccessDenial::ConcurrencyLimitReached("并发文件传输数已达上限，请稍后重试")
            })?)
        } else {
            None
        };
        Ok(FileOpPermit { config: snap, _upload_permit: upload_permit })
    }

    /// 校验实时音频采集推流权限（活跃远控会话自动继承会话内音频授权）。
    pub fn authorize_audio_session(&self, peer_id: EndpointId, provided_token: Option<&str>) -> Result<HostRuntimeConfig, AccessDenial> {
        let snap = self.check_peer(peer_id)?;
        let token_empty = provided_token.map(str::trim).unwrap_or("").is_empty();
        if let Some((_, allow_audio)) = self.active_session_grants(peer_id) {
            if !allow_audio {
                return Err(AccessDenial::FeatureDisabled("audio streaming is disabled on host"));
            }
            return Ok(snap);
        }
        if !snap.enable_audio {
            return Err(AccessDenial::FeatureDisabled("audio streaming is disabled on host"));
        }
        let is_allowlisted = !snap.allow_peers.is_empty() && snap.allow_peers.contains(&peer_id);
        if !(snap.unattended_access && is_allowlisted && token_empty) {
            self.verify_token_with_rate_limit(peer_id, snap.access_token.as_deref().map(String::as_str), provided_token)?;
        }
        Ok(snap)
    }
}

fn verify_access_token(expected: Option<&str>, provided: Option<&str>) -> bool {
    let Some(exp) = expected.filter(|s| !s.is_empty()) else {
        return true;
    };
    let Some(got) = provided else {
        return false;
    };
    constant_time_eq(exp.as_bytes(), got.as_bytes())
}

#[cfg(test)]
#[path = "access_gate_test.rs"]
mod tests;
