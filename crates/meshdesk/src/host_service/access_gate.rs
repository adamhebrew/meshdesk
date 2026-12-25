use std::sync::{Arc, RwLock};

use iroh::EndpointId;
use meshdesk_proto::constant_time_eq;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::HostRuntimeConfig;

/// 严格限制同时推流的远控桌面会话数（防止多端并发采图编码打满 CPU 与内存）。
pub const MAX_CONCURRENT_VIDEO_SESSIONS: usize = 1;
/// 严格限制同时进行的文件上传连接数（防止并发写盘打满 I/O 与内存）。
pub const MAX_CONCURRENT_FILE_SESSIONS: usize = 2;

/// 被控端接入拒绝原因（用于区分连接层拒绝与协议层错误回包）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessDenial {
    PeerNotAllowed,
    FeatureDisabled(&'static str),
    InvalidToken,
    ConcurrencyLimitReached(&'static str),
}

impl AccessDenial {
    pub fn message(&self) -> &'static str {
        match self {
            Self::PeerNotAllowed => "peer not in allowlist",
            Self::FeatureDisabled(msg) => msg,
            Self::InvalidToken => "invalid or missing access token",
            Self::ConcurrencyLimitReached(msg) => msg,
        }
    }
}

/// 视频会话并发许可（RAII：`Drop` 时自动归还并发槽位）。
#[derive(Debug)]
pub struct VideoSessionPermit {
    pub config: HostRuntimeConfig,
    _permit: OwnedSemaphorePermit,
}

/// 文件操作授权许可（上传操作附带 RAII 并发槽位）。
#[derive(Debug)]
pub struct FileOpPermit {
    pub config: HostRuntimeConfig,
    _upload_permit: Option<OwnedSemaphorePermit>,
}

/// 被控端统一访问控制与并发配额门禁（收敛白名单、访问口令、功能开关与并发槽位）。
#[derive(Debug, Clone)]
pub struct AccessGate {
    cfg: Arc<RwLock<HostRuntimeConfig>>,
    video_sem: Arc<Semaphore>,
    file_upload_sem: Arc<Semaphore>,
}

impl AccessGate {
    pub fn new(cfg: Arc<RwLock<HostRuntimeConfig>>) -> Self {
        Self {
            cfg,
            video_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_VIDEO_SESSIONS)),
            file_upload_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_FILE_SESSIONS)),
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

    /// 校验视频会话接入权限并占用 1 路并发视频槽位。
    pub fn authorize_video_session(
        &self,
        peer_id: EndpointId,
        provided_token: Option<&str>,
    ) -> Result<VideoSessionPermit, AccessDenial> {
        let snap = self.check_peer(peer_id)?;
        if !verify_access_token(
            snap.access_token.as_deref().map(String::as_str),
            provided_token,
        ) {
            return Err(AccessDenial::InvalidToken);
        }
        let permit = Arc::clone(&self.video_sem)
            .try_acquire_owned()
            .map_err(|_| {
                AccessDenial::ConcurrencyLimitReached(
                    "被控端已有活跃远控会话（已限制最大并发为 1 以保护 CPU 与内存）",
                )
            })?;
        Ok(VideoSessionPermit {
            config: snap,
            _permit: permit,
        })
    }

    /// 校验文件传输权限；上传请求（`is_push = true`）额外占用 1 路上传并发槽位。
    pub fn authorize_file_op(
        &self,
        peer_id: EndpointId,
        provided_token: Option<&str>,
        is_push: bool,
    ) -> Result<FileOpPermit, AccessDenial> {
        let snap = self.check_peer(peer_id)?;
        if !snap.enable_file_transfer {
            return Err(AccessDenial::FeatureDisabled(
                "file transfer is disabled on host",
            ));
        }
        if !verify_access_token(
            snap.access_token.as_deref().map(String::as_str),
            provided_token,
        ) {
            return Err(AccessDenial::InvalidToken);
        }
        let upload_permit = if is_push {
            Some(
                Arc::clone(&self.file_upload_sem)
                    .try_acquire_owned()
                    .map_err(|_| {
                        AccessDenial::ConcurrencyLimitReached("并发文件传输数已达上限，请稍后重试")
                    })?,
            )
        } else {
            None
        };
        Ok(FileOpPermit {
            config: snap,
            _upload_permit: upload_permit,
        })
    }

    /// 校验实时音频采集推流权限。
    pub fn authorize_audio_session(
        &self,
        peer_id: EndpointId,
        provided_token: Option<&str>,
    ) -> Result<HostRuntimeConfig, AccessDenial> {
        let snap = self.check_peer(peer_id)?;
        if !snap.enable_audio {
            return Err(AccessDenial::FeatureDisabled(
                "audio streaming is disabled on host",
            ));
        }
        if !verify_access_token(
            snap.access_token.as_deref().map(String::as_str),
            provided_token,
        ) {
            return Err(AccessDenial::InvalidToken);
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
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use iroh::SecretKey;

    use super::*;

    fn peer(seed: u8) -> EndpointId {
        SecretKey::from_bytes(&[seed; 32]).public()
    }

    fn base_cfg() -> HostRuntimeConfig {
        HostRuntimeConfig {
            allow_peers: Arc::new(HashSet::new()),
            access_token: Some(Arc::new("secret-pass".to_string())),
            transfer_dir: Arc::new(PathBuf::from("/tmp/meshdesk-test-shared")),
            enable_file_transfer: true,
            max_upload_file_mb: 256,
            max_transfer_dir_mb: 1024,
            allow_input: true,
            enable_clipboard: true,
            enable_audio: true,
            default_monitor: 0,
            default_bitrate_kbps: 4000,
        }
    }

    #[test]
    fn allowlist_blocks_unknown_peer_and_permits_listed_peer() {
        let allowed = peer(1);
        let stranger = peer(2);
        let mut cfg = base_cfg();
        cfg.allow_peers = Arc::new(HashSet::from([allowed]));

        let gate = AccessGate::new(Arc::new(RwLock::new(cfg)));
        assert!(gate.check_peer(allowed).is_ok());
        assert_eq!(gate.check_peer(stranger).unwrap_err(), AccessDenial::PeerNotAllowed);
    }

    #[test]
    fn video_session_checks_token_and_enforces_single_concurrency_with_raii_release() {
        let p = peer(3);
        let gate = AccessGate::new(Arc::new(RwLock::new(base_cfg())));

        assert_eq!(
            gate.authorize_video_session(p, Some("wrong")).unwrap_err(),
            AccessDenial::InvalidToken
        );
        assert_eq!(
            gate.authorize_video_session(p, None).unwrap_err(),
            AccessDenial::InvalidToken
        );

        let first = gate.authorize_video_session(p, Some("secret-pass")).unwrap();
        assert!(matches!(
            gate.authorize_video_session(p, Some("secret-pass")).unwrap_err(),
            AccessDenial::ConcurrencyLimitReached(_)
        ));

        drop(first);
        assert!(gate.authorize_video_session(p, Some("secret-pass")).is_ok());
    }

    #[test]
    fn file_op_checks_feature_flag_token_and_upload_concurrency_limit() {
        let p = peer(4);
        let mut cfg = base_cfg();
        cfg.enable_file_transfer = false;
        let disabled_gate = AccessGate::new(Arc::new(RwLock::new(cfg)));
        assert!(matches!(
            disabled_gate.authorize_file_op(p, Some("secret-pass"), false).unwrap_err(),
            AccessDenial::FeatureDisabled(_)
        ));

        let gate = AccessGate::new(Arc::new(RwLock::new(base_cfg())));
        assert_eq!(
            gate.authorize_file_op(p, Some("bad"), false).unwrap_err(),
            AccessDenial::InvalidToken
        );

        let push1 = gate.authorize_file_op(p, Some("secret-pass"), true).unwrap();
        let push2 = gate.authorize_file_op(p, Some("secret-pass"), true).unwrap();
        assert!(matches!(
            gate.authorize_file_op(p, Some("secret-pass"), true).unwrap_err(),
            AccessDenial::ConcurrencyLimitReached(_)
        ));
        // Read-only list/pull does not consume upload slots
        assert!(gate.authorize_file_op(p, Some("secret-pass"), false).is_ok());

        drop(push1);
        assert!(gate.authorize_file_op(p, Some("secret-pass"), true).is_ok());
        drop(push2);
    }

    #[test]
    fn audio_session_checks_feature_flag_and_token() {
        let p = peer(5);
        let mut cfg = base_cfg();
        cfg.enable_audio = false;
        let disabled_gate = AccessGate::new(Arc::new(RwLock::new(cfg)));
        assert!(matches!(
            disabled_gate.authorize_audio_session(p, Some("secret-pass")).unwrap_err(),
            AccessDenial::FeatureDisabled(_)
        ));

        let gate = AccessGate::new(Arc::new(RwLock::new(base_cfg())));
        assert_eq!(
            gate.authorize_audio_session(p, Some("nope")).unwrap_err(),
            AccessDenial::InvalidToken
        );
        assert!(gate.authorize_audio_session(p, Some("secret-pass")).is_ok());
    }
}
