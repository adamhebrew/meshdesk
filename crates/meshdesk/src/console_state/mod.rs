mod devices;
mod draft;
mod storage;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{Result, bail};
use iroh::RelayUrl;
use meshdesk_transport::config::{
    AppConfig, DEFAULT_MAX_SCREENSHOTS_MB, DEFAULT_MAX_TRANSFER_DIR_MB, DEFAULT_MAX_UPLOAD_FILE_MB,
    MAX_SAVED_DEVICES, SavedDevice, default_data_dir, resolve_data_path, save_app_config,
};
use meshdesk_transport::relay_ca::{load_pem_certificates, save_relay_ca_pem};

use crate::host_service::HostRuntimeConfig;
use crate::runtime_config::{
    CliOverrides, DEFAULT_BITRATE_KBPS, DEFAULT_FPS, DEFAULT_KEY_FILE, DEFAULT_MAX_WIDTH,
    DEFAULT_MONITOR, DEFAULT_TRANSFER_DIR, clamp_fps, clamp_screenshots_mb, clamp_transfer_dir_mb,
    clamp_upload_file_mb, resolve_host_config,
};

pub use draft::{
    CleanupOutcome, ConfigDraft, DeviceDraft, FileRow, SaveOutcome, SecurityPosture, format_bytes,
    parse_target_auto,
};

/// 桌面控制台的无头领域状态深模块：
/// 集中管理配置草稿、TOML 持久化与 Host 热重载、Peer 设备簿、Access Gate 白名单、
/// Storage Governance 统计与清理，以及 Remote Session Spec / PeerTarget 解析。
pub struct ConsoleState {
    pub draft: ConfigDraft,

    pub(crate) saved_cfg: AppConfig,
    saved_draft: ConfigDraft,
    saved_allow_peers: Vec<String>,
    pub(crate) dirty: bool,
    pub(crate) devices: Vec<SavedDevice>,
    pub(crate) allow_peers: Vec<String>,
    pub(crate) local_files: Vec<FileRow>,
    pub(crate) local_shared_bytes: u64,
    pub(crate) screenshots_bytes: u64,

    host_cfg: Arc<RwLock<HostRuntimeConfig>>,
    pub(crate) config_path: PathBuf,
    pub(crate) active_relay_url: Option<RelayUrl>,
    pub(crate) active_relay_ca_cert: Option<PathBuf>,
    pub(crate) active_key_path: PathBuf,
}

impl ConsoleState {
    pub fn new(
        app_cfg: AppConfig,
        host_cfg: Arc<RwLock<HostRuntimeConfig>>,
        config_path: PathBuf,
        active_relay_url: Option<RelayUrl>,
        active_relay_ca_cert: Option<PathBuf>,
        active_key_path: PathBuf,
    ) -> Self {
        let initial_target = app_cfg.client.peer_id.clone().unwrap_or_default();
        let mut state = Self {
            draft: ConfigDraft {
                quick_target: initial_target,
                ..ConfigDraft::default()
            },
            saved_cfg: app_cfg.clone(),
            saved_draft: ConfigDraft::default(),
            saved_allow_peers: Vec::new(),
            dirty: false,
            devices: Vec::new(),
            allow_peers: Vec::new(),
            local_files: Vec::new(),
            local_shared_bytes: 0,
            screenshots_bytes: 0,
            host_cfg,
            config_path,
            active_relay_url,
            active_relay_ca_cert,
            active_key_path,
        };
        state.load_from_config(&app_cfg);
        state
    }

    pub fn dirty(&self) -> bool {
        self.dirty
            || !self.draft.settings_eq(&self.saved_draft)
            || self.allow_peers != self.saved_allow_peers
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn saved_cfg(&self) -> &AppConfig {
        &self.saved_cfg
    }

    pub fn devices(&self) -> &[SavedDevice] {
        &self.devices
    }

    pub fn allow_peers(&self) -> &[String] {
        &self.allow_peers
    }

    pub fn local_files(&self) -> &[FileRow] {
        &self.local_files
    }

    pub fn local_shared_bytes(&self) -> u64 {
        self.local_shared_bytes
    }

    pub fn screenshots_bytes(&self) -> u64 {
        self.screenshots_bytes
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn active_relay_url(&self) -> Option<&RelayUrl> {
        self.active_relay_url.as_ref()
    }

    pub fn active_relay_ca_cert(&self) -> Option<&Path> {
        self.active_relay_ca_cert.as_deref()
    }

    pub fn import_relay_ca_pem(&mut self, pem_text: &str) -> Result<PathBuf> {
        let base_dir = self
            .config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(default_data_dir);
        let saved = save_relay_ca_pem(&base_dir, pem_text)?;
        self.draft.relay_ca_cert_str = saved.display().to_string();
        self.dirty = true;
        Ok(saved)
    }

    pub fn load_from_config(&mut self, cfg: &AppConfig) {
        self.draft.relay_url_str = cfg.relay_url.clone().unwrap_or_default();
        self.draft.relay_ca_cert_str = cfg
            .relay_ca_cert
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.draft.key_path_str = cfg
            .key_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| DEFAULT_KEY_FILE.to_string());
        self.draft.access_token_str = cfg.access_token.clone().unwrap_or_default();
        self.draft.codec_backend = cfg
            .codec_backend
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "auto".to_string());

        let h = &cfg.host;
        self.draft.host_enabled = h.enabled.unwrap_or(true);
        self.draft.host_unattended_access = h.unattended_access.unwrap_or(true);
        self.draft.host_allow_input = h.allow_input.unwrap_or(true);
        self.draft.host_file_transfer = h.file_transfer.unwrap_or(true);
        self.draft.host_clipboard = h.clipboard.unwrap_or(true);
        self.draft.host_audio = h.audio.unwrap_or(true);
        self.draft.host_monitor = h.monitor.unwrap_or(DEFAULT_MONITOR);
        self.draft.host_transfer_dir = h
            .transfer_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| DEFAULT_TRANSFER_DIR.to_string());
        self.draft.host_max_upload_mb =
            clamp_upload_file_mb(h.max_upload_file_mb.unwrap_or(DEFAULT_MAX_UPLOAD_FILE_MB));
        self.draft.host_max_transfer_dir_mb =
            clamp_transfer_dir_mb(h.max_transfer_dir_mb.unwrap_or(DEFAULT_MAX_TRANSFER_DIR_MB));
        self.draft.host_bitrate_kbps = h.bitrate_kbps.unwrap_or(DEFAULT_BITRATE_KBPS);
        self.draft.host_access_token = h.access_token.clone().unwrap_or_default();
        self.allow_peers = h.allow_peers.clone();

        let c = &cfg.client;
        self.draft.client_peer_id = c.peer_id.clone().unwrap_or_default();
        if self.draft.quick_target.trim().is_empty() && !self.draft.client_peer_id.is_empty() {
            self.draft.quick_target = self.draft.client_peer_id.clone();
        }
        self.draft.client_access_token = c.access_token.clone().unwrap_or_default();
        self.draft.client_max_width = c.max_width.unwrap_or(DEFAULT_MAX_WIDTH);
        self.draft.client_fps = clamp_fps(c.fps.unwrap_or(DEFAULT_FPS));
        self.draft.client_bitrate_kbps = c.bitrate_kbps.unwrap_or(DEFAULT_BITRATE_KBPS);
        self.draft.client_monitor = c.monitor.unwrap_or(DEFAULT_MONITOR);
        self.draft.client_view_only = c.view_only.unwrap_or(false);
        self.draft.client_clipboard = c.clipboard.unwrap_or(true);
        self.draft.client_audio = c.audio.unwrap_or(true);
        self.draft.client_auto_reconnect = c.auto_reconnect.unwrap_or(true);
        self.draft.client_max_screenshots_mb =
            clamp_screenshots_mb(c.max_screenshots_mb.unwrap_or(DEFAULT_MAX_SCREENSHOTS_MB));
        self.draft.client_auto_aspect_snap = c.auto_aspect_snap.unwrap_or(true);
        self.draft.client_scale_filter = c
            .scale_filter
            .clone()
            .unwrap_or_else(|| "auto".to_string());
        self.draft.client_match_host_display_mode = c.match_host_display_mode.unwrap_or(false);
        self.draft.client_preferred_remote_resolution = c
            .preferred_remote_resolution
            .clone()
            .unwrap_or_default();

        self.devices = cfg.devices.iter().take(MAX_SAVED_DEVICES).cloned().collect();
        self.saved_draft = self.draft.clone();
        self.saved_allow_peers = self.allow_peers.clone();
        self.dirty = false;
    }

    pub fn discard_changes(&mut self) {
        let prev = self.saved_cfg.clone();
        self.load_from_config(&prev);
    }

    pub fn collect_config(&self) -> AppConfig {
        let opt = |s: &str| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };
        let opt_path = |s: &str, default: &str| {
            let t = s.trim();
            Some(PathBuf::from(if t.is_empty() { default } else { t }))
        };

        let codec_backend = match self.draft.codec_backend.trim().to_ascii_lowercase().as_str() {
            "hw" | "hardware" => Some("hw".to_string()),
            "sw" | "software" => Some("sw".to_string()),
            _ => None,
        };
        let mut cfg = AppConfig {
            relay_url: opt(&self.draft.relay_url_str),
            relay_ca_cert: opt(&self.draft.relay_ca_cert_str).map(PathBuf::from),
            key_path: opt_path(&self.draft.key_path_str, DEFAULT_KEY_FILE),
            access_token: opt(&self.draft.access_token_str),
            codec_backend,
            ..AppConfig::default()
        };

        cfg.host.enabled = Some(self.draft.host_enabled);
        cfg.host.unattended_access = Some(self.draft.host_unattended_access);
        cfg.host.allow_peers = self
            .allow_peers
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        cfg.host.access_token = opt(&self.draft.host_access_token);
        cfg.host.transfer_dir = opt_path(&self.draft.host_transfer_dir, DEFAULT_TRANSFER_DIR);
        cfg.host.file_transfer = Some(self.draft.host_file_transfer);
        cfg.host.max_upload_file_mb = Some(clamp_upload_file_mb(self.draft.host_max_upload_mb));
        cfg.host.max_transfer_dir_mb =
            Some(clamp_transfer_dir_mb(self.draft.host_max_transfer_dir_mb));
        cfg.host.monitor = Some(self.draft.host_monitor);
        cfg.host.bitrate_kbps = Some(self.draft.host_bitrate_kbps);
        cfg.host.allow_input = Some(self.draft.host_allow_input);
        cfg.host.clipboard = Some(self.draft.host_clipboard);
        cfg.host.audio = Some(self.draft.host_audio);

        cfg.client.peer_id = opt(&self.draft.client_peer_id);
        cfg.client.access_token = opt(&self.draft.client_access_token);
        cfg.client.max_width = Some(self.draft.client_max_width);
        cfg.client.fps = Some(clamp_fps(self.draft.client_fps));
        cfg.client.bitrate_kbps = Some(self.draft.client_bitrate_kbps);
        cfg.client.monitor = Some(self.draft.client_monitor);
        cfg.client.view_only = Some(self.draft.client_view_only);
        cfg.client.clipboard = Some(self.draft.client_clipboard);
        cfg.client.audio = Some(self.draft.client_audio);
        cfg.client.auto_reconnect = Some(self.draft.client_auto_reconnect);
        cfg.client.max_screenshots_mb =
            Some(clamp_screenshots_mb(self.draft.client_max_screenshots_mb));
        cfg.client.auto_aspect_snap = Some(self.draft.client_auto_aspect_snap);
        cfg.client.scale_filter = Some(self.draft.client_scale_filter.clone());
        cfg.client.match_host_display_mode = Some(self.draft.client_match_host_display_mode);
        cfg.client.preferred_remote_resolution = opt(&self.draft.client_preferred_remote_resolution);

        cfg.devices = self
            .devices
            .iter()
            .take(MAX_SAVED_DEVICES)
            .cloned()
            .collect();
        cfg
    }

    pub fn save(&mut self) -> Result<SaveOutcome> {
        let next_cfg = self.collect_config();
        if let Some(raw) = &next_cfg.relay_url
            && let Err(err) = raw.parse::<RelayUrl>()
        {
            bail!("中继地址无效：{err}");
        }
        let resolved_next_ca = next_cfg
            .relay_ca_cert
            .as_deref()
            .map(resolve_data_path);
        if let Some(ca_path) = &resolved_next_ca {
            load_pem_certificates(ca_path)
                .map_err(|err| anyhow::anyhow!("私有中继 CA 证书无效：{err}"))?;
        }

        let next_host_runtime = resolve_host_config(&next_cfg, &CliOverrides::default())
            .map_err(|err| anyhow::anyhow!("被控端配置校验失败：{err}"))?;

        let rendered = save_app_config(&self.config_path, &next_cfg)
            .map_err(|err| anyhow::anyhow!("保存 meshdesk.toml 失败：{err}"))?;

        {
            let mut guard = self.host_cfg.write().unwrap_or_else(|e| e.into_inner());
            *guard = next_host_runtime;
        }

        let active_relay_str = self.active_relay_url.as_ref().map(|u| u.to_string());
        let relay_changed = next_cfg.relay_url.as_deref() != active_relay_str.as_deref();
        let ca_changed = resolved_next_ca != self.active_relay_ca_cert;
        let next_key = next_cfg
            .key_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_KEY_FILE));
        let key_changed = next_key != self.active_key_path;
        let restart_required = relay_changed || ca_changed || key_changed;

        self.saved_cfg = next_cfg;
        self.saved_draft = self.draft.clone();
        self.saved_allow_peers = self.allow_peers.clone();
        self.dirty = false;
        self.refresh_local_storage_stats();

        let message = if restart_required {
            "配置已保存（被控参数已热生效；中继地址、私有 CA 证书或私钥路径变更将在重启 MeshDesk 后生效）"
                .to_string()
        } else {
            "配置已保存至 meshdesk.toml，被控端参数已即时热重载！".to_string()
        };

        Ok(SaveOutcome {
            restart_required,
            rendered_toml: rendered,
            message,
        })
    }

    pub fn apply_preset(&mut self, max_width: u16, fps: u8, bitrate_kbps: u32, view_only: bool) {
        self.draft.client_max_width = max_width;
        self.draft.client_fps = clamp_fps(fps);
        self.draft.client_bitrate_kbps = bitrate_kbps;
        self.draft.client_view_only = view_only;
        self.dirty = true;
    }

    pub fn security_posture(&self) -> SecurityPosture {
        let has_relay = !self.draft.relay_url_str.trim().is_empty();
        let has_token = !self.draft.access_token_str.trim().is_empty()
            || !self.draft.host_access_token.trim().is_empty();
        let has_allowlist = !self.allow_peers.is_empty();
        let score = usize::from(has_relay) + usize::from(has_token) + usize::from(has_allowlist);
        SecurityPosture {
            score,
            has_relay,
            has_token,
            has_allowlist,
        }
    }
}
