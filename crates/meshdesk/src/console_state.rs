use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use iroh::RelayUrl;
use meshdesk_transport::{
    config::{
        AppConfig, DEFAULT_MAX_SCREENSHOTS_MB, DEFAULT_MAX_TRANSFER_DIR_MB,
        DEFAULT_MAX_UPLOAD_FILE_MB, MAX_SAVED_DEVICES, SavedDevice, resolve_data_path,
        save_app_config,
    },
    resolve_target_addr,
    storage::{HygieneMode, StorageGovernance, StoragePolicy},
};

use crate::host_service::HostRuntimeConfig;
use crate::remote_client::PeerTarget;
use crate::runtime_config::{
    CliOverrides, DEFAULT_BITRATE_KBPS, DEFAULT_FPS, DEFAULT_KEY_FILE, DEFAULT_MAX_WIDTH,
    DEFAULT_MONITOR, DEFAULT_TRANSFER_DIR, RemoteSessionSpec, build_session_spec_from_app,
    clamp_fps, clamp_screenshots_mb, clamp_transfer_dir_mb, clamp_upload_file_mb,
    resolve_host_config,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityPosture {
    pub score: usize,
    pub has_relay: bool,
    pub has_token: bool,
    pub has_allowlist: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DeviceDraft {
    pub name: String,
    pub peer_id: String,
    pub group: String,
    pub note: String,
    pub pinned: bool,
}

#[derive(Debug, Clone)]
pub struct SaveOutcome {
    #[allow(dead_code)]
    pub restart_required: bool,
    pub rendered_toml: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct CleanupOutcome {
    #[allow(dead_code)]
    pub removed_part_files: usize,
    #[allow(dead_code)]
    pub pruned_screenshots: usize,
    #[allow(dead_code)]
    pub truncated_logs: usize,
    #[allow(dead_code)]
    pub reclaimed_bytes: u64,
    pub message: String,
}

/// 可直接由 UI 表单双向绑定的配置草稿字段集合（零 `egui`/`eframe` 依赖）。
#[derive(Debug, Clone)]
pub struct ConfigDraft {
    pub quick_target: String,

    // common
    pub relay_url_str: String,
    pub key_path_str: String,
    pub access_token_str: String,

    // host
    pub host_enabled: bool,
    pub host_allow_input: bool,
    pub host_file_transfer: bool,
    pub host_clipboard: bool,
    pub host_audio: bool,
    pub host_monitor: usize,
    pub host_transfer_dir: String,
    pub host_max_upload_mb: u64,
    pub host_max_transfer_dir_mb: u64,
    pub host_bitrate_kbps: u32,
    pub host_access_token: String,

    // client
    pub client_peer_id: String,
    pub client_access_token: String,
    pub client_max_width: u16,
    pub client_fps: u8,
    pub client_bitrate_kbps: u32,
    pub client_monitor: usize,
    pub client_view_only: bool,
    pub client_clipboard: bool,
    pub client_audio: bool,
    pub client_auto_reconnect: bool,
    pub client_max_screenshots_mb: u64,
    pub client_auto_aspect_snap: bool,
    pub client_scale_filter: String,
    pub client_match_host_display_mode: bool,
    pub client_preferred_remote_resolution: String,
}

impl Default for ConfigDraft {
    fn default() -> Self {
        Self {
            quick_target: String::new(),
            relay_url_str: String::new(),
            key_path_str: DEFAULT_KEY_FILE.to_string(),
            access_token_str: String::new(),
            host_enabled: true,
            host_allow_input: true,
            host_file_transfer: true,
            host_clipboard: true,
            host_audio: true,
            host_monitor: DEFAULT_MONITOR,
            host_transfer_dir: DEFAULT_TRANSFER_DIR.to_string(),
            host_max_upload_mb: DEFAULT_MAX_UPLOAD_FILE_MB,
            host_max_transfer_dir_mb: DEFAULT_MAX_TRANSFER_DIR_MB,
            host_bitrate_kbps: DEFAULT_BITRATE_KBPS,
            host_access_token: String::new(),
            client_peer_id: String::new(),
            client_access_token: String::new(),
            client_max_width: DEFAULT_MAX_WIDTH,
            client_fps: DEFAULT_FPS,
            client_bitrate_kbps: DEFAULT_BITRATE_KBPS,
            client_monitor: DEFAULT_MONITOR,
            client_view_only: false,
            client_clipboard: true,
            client_audio: true,
            client_auto_reconnect: true,
            client_max_screenshots_mb: DEFAULT_MAX_SCREENSHOTS_MB,
            client_auto_aspect_snap: true,
            client_scale_filter: "auto".to_string(),
            client_match_host_display_mode: false,
            client_preferred_remote_resolution: String::new(),
        }
    }
}

/// 桌面控制台的无头领域状态深模块：
/// 集中管理配置草稿、TOML 持久化与 Host 热重载、Peer 设备簿、Access Gate 白名单、
/// Storage Governance 统计与清理，以及 Remote Session Spec / PeerTarget 解析。
pub struct ConsoleState {
    pub draft: ConfigDraft,

    saved_cfg: AppConfig,
    dirty: bool,
    devices: Vec<SavedDevice>,
    allow_peers: Vec<String>,
    local_files: Vec<FileRow>,
    local_shared_bytes: u64,
    screenshots_bytes: u64,

    host_cfg: Arc<RwLock<HostRuntimeConfig>>,
    config_path: PathBuf,
    active_relay_url: Option<RelayUrl>,
    active_key_path: PathBuf,
}

impl ConsoleState {
    pub fn new(
        app_cfg: AppConfig,
        host_cfg: Arc<RwLock<HostRuntimeConfig>>,
        config_path: PathBuf,
        active_relay_url: Option<RelayUrl>,
        active_key_path: PathBuf,
    ) -> Self {
        let initial_target = app_cfg.client.peer_id.clone().unwrap_or_default();
        let mut state = Self {
            draft: ConfigDraft {
                quick_target: initial_target,
                ..ConfigDraft::default()
            },
            saved_cfg: app_cfg.clone(),
            dirty: false,
            devices: Vec::new(),
            allow_peers: Vec::new(),
            local_files: Vec::new(),
            local_shared_bytes: 0,
            screenshots_bytes: 0,
            host_cfg,
            config_path,
            active_relay_url,
            active_key_path,
        };
        state.load_from_config(&app_cfg);
        state
    }

    pub fn dirty(&self) -> bool {
        self.dirty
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

    pub fn load_from_config(&mut self, cfg: &AppConfig) {
        self.draft.relay_url_str = cfg.relay_url.clone().unwrap_or_default();
        self.draft.key_path_str = cfg
            .key_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| DEFAULT_KEY_FILE.to_string());
        self.draft.access_token_str = cfg.access_token.clone().unwrap_or_default();

        let h = &cfg.host;
        self.draft.host_enabled = h.enabled.unwrap_or(true);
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

        let mut cfg = AppConfig {
            relay_url: opt(&self.draft.relay_url_str),
            key_path: opt_path(&self.draft.key_path_str, DEFAULT_KEY_FILE),
            access_token: opt(&self.draft.access_token_str),
            ..AppConfig::default()
        };

        cfg.host.enabled = Some(self.draft.host_enabled);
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
        let next_key = next_cfg
            .key_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_KEY_FILE));
        let key_changed = next_key != self.active_key_path;
        let restart_required = relay_changed || key_changed;

        self.saved_cfg = next_cfg;
        self.dirty = false;
        self.refresh_local_storage_stats();

        let message = if restart_required {
            "配置已保存（被控参数已热生效；中继地址或私钥路径变更将在重启 MeshDesk 后生效）"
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

    pub fn apply_preset(
        &mut self,
        max_width: u16,
        fps: u8,
        bitrate_kbps: u32,
        view_only: bool,
    ) {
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

    pub fn touch_device_connected(&mut self, target: &str) -> Option<String> {
        let now = now_unix_secs();
        if let Some(dev) = self.devices.iter_mut().find(|d| d.peer_id == target) {
            dev.last_connected_unix = now;
            let cfg = self.collect_config();
            if let Ok(rendered) = save_app_config(&self.config_path, &cfg) {
                self.saved_cfg = cfg;
                return Some(rendered);
            }
        }
        None
    }

    pub fn upsert_device(
        &mut self,
        editing_idx: Option<usize>,
        input: DeviceDraft,
    ) -> Result<(String, SaveOutcome)> {
        let name = input.name.trim().to_string();
        let peer_id = input.peer_id.trim().to_string();
        let group = {
            let g = input.group.trim();
            if g.is_empty() {
                "默认".to_string()
            } else {
                g.to_string()
            }
        };
        let note = input.note.trim().to_string();

        if name.is_empty() || peer_id.is_empty() {
            bail!("请填写设备别名与远端节点 ID");
        }

        if let Some(idx) = editing_idx {
            if let Some(d) = self.devices.get_mut(idx) {
                d.name = name.clone();
                d.peer_id = peer_id;
                d.group = group;
                d.note = note;
                d.pinned = input.pinned;
            }
        } else if let Some(existing) = self.devices.iter_mut().find(|d| d.peer_id == peer_id) {
            existing.name = name.clone();
            existing.group = group;
            existing.note = note;
            existing.pinned = input.pinned;
        } else {
            if self.devices.len() >= MAX_SAVED_DEVICES {
                bail!("设备簿已达到上限（{MAX_SAVED_DEVICES} 台），请先清理旧设备");
            }
            self.devices.push(SavedDevice {
                name: name.clone(),
                peer_id,
                group,
                note,
                pinned: input.pinned,
                last_connected_unix: 0,
            });
        }

        let outcome = self.save()?;
        Ok((name, outcome))
    }

    pub fn toggle_device_pin(&mut self, idx: usize) -> Result<Option<SaveOutcome>> {
        let Some(dev) = self.devices.get_mut(idx) else {
            return Ok(None);
        };
        dev.pinned = !dev.pinned;
        let outcome = self.save()?;
        Ok(Some(outcome))
    }

    pub fn delete_device(&mut self, idx: usize) -> Result<Option<(String, SaveOutcome)>> {
        if idx >= self.devices.len() {
            return Ok(None);
        }
        let removed = self.devices.remove(idx);
        let outcome = self.save()?;
        Ok(Some((removed.name, outcome)))
    }

    pub fn device_groups(&self) -> Vec<String> {
        let mut groups: Vec<String> = vec!["全部".to_string(), "★ 置顶".to_string()];
        for d in &self.devices {
            if !d.group.is_empty() && !groups.iter().any(|g| g == &d.group) {
                groups.push(d.group.clone());
            }
        }
        groups
    }

    pub fn visible_device_indices(&self, group_filter: &str, keyword: &str) -> Vec<usize> {
        let kw = keyword.trim().to_ascii_lowercase();
        let mut indices: Vec<usize> = self
            .devices
            .iter()
            .enumerate()
            .filter(|(_, d)| {
                let group_ok = match group_filter {
                    "全部" => true,
                    "★ 置顶" => d.pinned,
                    other => d.group == other,
                };
                let kw_ok = kw.is_empty()
                    || d.name.to_ascii_lowercase().contains(&kw)
                    || d.peer_id.to_ascii_lowercase().contains(&kw)
                    || d.group.to_ascii_lowercase().contains(&kw)
                    || d.note.to_ascii_lowercase().contains(&kw);
                group_ok && kw_ok
            })
            .map(|(i, _)| i)
            .collect();

        indices.sort_by(|&a, &b| {
            let da = &self.devices[a];
            let db = &self.devices[b];
            db.pinned
                .cmp(&da.pinned)
                .then_with(|| db.last_connected_unix.cmp(&da.last_connected_unix))
                .then_with(|| da.name.cmp(&db.name))
        });
        indices
    }

    pub fn top_device_indices(&self, limit: usize) -> Vec<usize> {
        let mut indices: Vec<usize> = (0..self.devices.len()).collect();
        indices.sort_by(|&a, &b| {
            let da = &self.devices[a];
            let db = &self.devices[b];
            db.pinned
                .cmp(&da.pinned)
                .then_with(|| db.last_connected_unix.cmp(&da.last_connected_unix))
        });
        indices.truncate(limit);
        indices
    }

    pub fn add_allow_peers_raw(&mut self, raw: &str) -> usize {
        let mut added = 0;
        for item in raw.trim().split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
            let s = item.trim();
            if !s.is_empty() && !self.allow_peers.iter().any(|p| p == s) {
                self.allow_peers.push(s.to_string());
                self.dirty = true;
                added += 1;
            }
        }
        added
    }

    pub fn add_allow_peer_and_save(&mut self, peer: String) -> Result<Option<SaveOutcome>> {
        let trimmed = peer.trim();
        if trimmed.is_empty() || self.allow_peers.iter().any(|x| x == trimmed) {
            return Ok(None);
        }
        self.allow_peers.push(trimmed.to_string());
        let outcome = self.save()?;
        Ok(Some(outcome))
    }

    pub fn remove_allow_peer(&mut self, idx: usize) -> bool {
        if idx < self.allow_peers.len() {
            self.allow_peers.remove(idx);
            self.dirty = true;
            true
        } else {
            false
        }
    }

    pub fn effective_relay_url(&self) -> Result<Option<RelayUrl>> {
        let raw = self.draft.relay_url_str.trim();
        if !raw.is_empty() {
            Ok(Some(raw.parse::<RelayUrl>().context("中继地址格式无效")?))
        } else {
            Ok(self.active_relay_url.clone())
        }
    }

    pub fn effective_client_token(&self) -> Option<String> {
        let c = self.draft.client_access_token.trim();
        if !c.is_empty() {
            return Some(c.to_string());
        }
        let g = self.draft.access_token_str.trim();
        if !g.is_empty() {
            return Some(g.to_string());
        }
        None
    }

    pub fn active_target_str(&self) -> String {
        let q = self.draft.quick_target.trim();
        if !q.is_empty() {
            q.to_string()
        } else {
            self.draft.client_peer_id.trim().to_string()
        }
    }

    pub fn resolve_peer_target(
        &self,
        override_target: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<PeerTarget> {
        let target = match override_target {
            Some(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => self.active_target_str(),
        };
        if target.is_empty() {
            bail!("请先输入远端节点 ID 或连接凭证");
        }
        let relay = self.effective_relay_url()?;
        let (_, addr) = parse_target_auto(&target, relay.as_ref())
            .map_err(|err| anyhow::anyhow!("目标地址无效：{err}"))?;
        Ok(PeerTarget {
            addr,
            access_token: self.effective_client_token(),
            timeout,
        })
    }

    pub fn build_session_spec(
        &self,
        override_target: Option<&str>,
        force_view_only: bool,
    ) -> Result<(String, RemoteSessionSpec)> {
        let target = match override_target {
            Some(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => self.active_target_str(),
        };
        let draft_cfg = self.collect_config();
        let spec = build_session_spec_from_app(
            &draft_cfg,
            &target,
            force_view_only,
            self.active_relay_url.as_ref(),
            Some(&self.active_key_path),
        )?;
        Ok((target, spec))
    }

    pub fn resolved_transfer_dir(&self) -> PathBuf {
        let raw = self.draft.host_transfer_dir.trim();
        let rel = if raw.is_empty() {
            DEFAULT_TRANSFER_DIR
        } else {
            raw
        };
        resolve_data_path(Path::new(rel))
    }

    pub fn storage_governance(&self) -> StorageGovernance {
        StorageGovernance::new(StoragePolicy::from_mb(
            self.resolved_transfer_dir(),
            self.draft.host_max_upload_mb,
            self.draft.host_max_transfer_dir_mb,
            self.draft.client_max_screenshots_mb,
        ))
    }

    pub fn resolved_screenshots_dir(&self) -> PathBuf {
        self.storage_governance().screenshots_dir().to_path_buf()
    }

    pub fn refresh_local_storage_stats(&mut self) {
        let gov = self.storage_governance();
        let shared_dir = gov.shared_dir().to_path_buf();
        let _ = std::fs::create_dir_all(&shared_dir);
        let usage = gov.usage();
        self.local_shared_bytes = usage.shared_dir_bytes;
        self.screenshots_bytes = usage.screenshots_bytes;

        let mut rows = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&shared_dir) {
            for entry in rd.flatten() {
                if let Ok(meta) = entry.metadata()
                    && meta.is_file()
                    && let Some(name) = entry.file_name().to_str()
                {
                    if name.ends_with(".meshdesk.part") {
                        continue;
                    }
                    rows.push(FileRow {
                        name: name.to_string(),
                        size: meta.len(),
                    });
                }
            }
        }
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        self.local_files = rows;
    }

    pub fn run_manual_cleanup(&mut self) -> CleanupOutcome {
        let report = self.storage_governance().run_hygiene(HygieneMode::Manual);
        self.refresh_local_storage_stats();
        let message = if report.total_actions() == 0 {
            "检查完成，当前没有可清理的残留分片、超限截图或超大日志".to_string()
        } else {
            format!(
                "清理完成：移除 {} 个残留分片、裁剪 {} 张旧截图、截断 {} 个超大日志，共释放 {}",
                report.removed_part_files,
                report.pruned_screenshots,
                report.truncated_logs,
                format_bytes(report.reclaimed_bytes)
            )
        };
        CleanupOutcome {
            removed_part_files: report.removed_part_files,
            pruned_screenshots: report.pruned_screenshots,
            truncated_logs: report.truncated_logs,
            reclaimed_bytes: report.reclaimed_bytes,
            message,
        }
    }
}

pub fn parse_target_auto(
    raw_target: &str,
    relay_url: Option<&RelayUrl>,
) -> Result<(bool, iroh::EndpointAddr)> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        bail!("请先填写远端节点 ID 或连接凭证");
    }
    if let Ok(addr) = resolve_target_addr(Some(trimmed), None, relay_url) {
        return Ok((true, addr));
    }
    let addr = resolve_target_addr(None, Some(trimmed), relay_url)?;
    Ok((false, addr))
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_073_741_824 {
        format!("{:.2} GiB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.2} MiB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    use iroh::SecretKey;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TestEnv {
        root: PathBuf,
        state: ConsoleState,
        host_cfg: Arc<RwLock<HostRuntimeConfig>>,
    }

    impl TestEnv {
        fn new(app_cfg: AppConfig) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "meshdesk-console-state-test-{}-{}",
                std::process::id(),
                seq
            ));
            let shared_dir = root.join("shared");
            let _ = std::fs::create_dir_all(&shared_dir);
            let config_path = root.join("meshdesk.toml");
            let key_path = PathBuf::from(DEFAULT_KEY_FILE);

            let host_cfg = Arc::new(RwLock::new(HostRuntimeConfig {
                allow_peers: Arc::new(HashSet::new()),
                access_token: None,
                transfer_dir: Arc::new(shared_dir.clone()),
                enable_file_transfer: true,
                max_upload_file_mb: DEFAULT_MAX_UPLOAD_FILE_MB,
                max_transfer_dir_mb: DEFAULT_MAX_TRANSFER_DIR_MB,
                allow_input: true,
                enable_clipboard: true,
                enable_audio: true,
                default_monitor: 0,
                default_bitrate_kbps: DEFAULT_BITRATE_KBPS,
            }));

            let mut cfg = app_cfg;
            if cfg.host.transfer_dir.is_none() {
                cfg.host.transfer_dir = Some(shared_dir);
            }

            let state = ConsoleState::new(
                cfg,
                Arc::clone(&host_cfg),
                config_path,
                None,
                key_path,
            );
            Self {
                root,
                state,
                host_cfg,
            }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn sample_peer_id(seed: u8) -> String {
        SecretKey::from_bytes(&[seed; 32]).public().to_string()
    }

    #[test]
    fn config_save_hot_reloads_host_and_tracks_restart_requirement() {
        let mut env = TestEnv::new(AppConfig::default());
        let peer_a = sample_peer_id(11);

        env.state.draft.host_allow_input = false;
        env.state.draft.host_bitrate_kbps = 9000;
        env.state.draft.access_token_str = "mesh-secret".to_string();
        assert_eq!(env.state.add_allow_peers_raw(&peer_a), 1);
        assert!(env.state.dirty());

        let outcome = env.state.save().expect("valid save must succeed");
        assert!(!outcome.restart_required);
        assert!(!env.state.dirty());
        assert!(env.state.config_path().exists());
        assert!(outcome.rendered_toml.contains("mesh-secret"));

        // HostRuntimeConfig should be hot-reloaded in place
        let guard = env.host_cfg.read().unwrap();
        assert!(!guard.allow_input);
        assert_eq!(guard.default_bitrate_kbps, 9000);
        assert_eq!(guard.allow_peers.len(), 1);
        assert_eq!(
            guard.access_token.as_deref().map(String::as_str),
            Some("mesh-secret")
        );
        drop(guard);

        // Changing relay_url requires restart
        env.state.draft.relay_url_str = "http://127.0.0.1:3340".to_string();
        let outcome2 = env.state.save().expect("valid relay save must succeed");
        assert!(outcome2.restart_required);

        // Unsaved draft edits revert cleanly on discard_changes
        env.state.draft.host_bitrate_kbps = 1234;
        env.state.mark_dirty();
        env.state.discard_changes();
        assert_eq!(env.state.draft.host_bitrate_kbps, 9000);
        assert!(!env.state.dirty());
    }

    #[test]
    fn save_rejects_invalid_relay_or_allowlist_without_corrupting_state() {
        let mut env = TestEnv::new(AppConfig::default());
        env.state.draft.relay_url_str = "not a url".to_string();
        let err = env.state.save().expect_err("invalid relay must fail");
        assert!(err.to_string().contains("中继地址无效"));

        env.state.draft.relay_url_str.clear();
        env.state.add_allow_peers_raw("bad-peer-id");
        let err = env.state.save().expect_err("invalid allowlist must fail");
        assert!(err.to_string().contains("被控端配置校验失败"));
        assert!(!env.state.config_path().exists());
    }

    #[test]
    fn device_book_crud_dedup_pin_sort_filter_and_cap() {
        let mut env = TestEnv::new(AppConfig::default());
        let p1 = sample_peer_id(1);
        let p2 = sample_peer_id(2);

        let (name1, _) = env
            .state
            .upsert_device(
                None,
                DeviceDraft {
                    name: "办公室主机".to_string(),
                    peer_id: p1.clone(),
                    group: "公司".to_string(),
                    note: "Win11".to_string(),
                    pinned: false,
                },
            )
            .unwrap();
        assert_eq!(name1, "办公室主机");

        env.state
            .upsert_device(
                None,
                DeviceDraft {
                    name: "家里 Mac".to_string(),
                    peer_id: p2.clone(),
                    group: "家用".to_string(),
                    note: "M4".to_string(),
                    pinned: true,
                },
            )
            .unwrap();

        // Dedup by peer_id updates existing record instead of duplicating
        env.state
            .upsert_device(
                None,
                DeviceDraft {
                    name: "办公室主力机".to_string(),
                    peer_id: p1.clone(),
                    group: "公司".to_string(),
                    note: "Updated".to_string(),
                    pinned: false,
                },
            )
            .unwrap();
        assert_eq!(env.state.devices().len(), 2);

        // Pinned device sorts first
        let visible_all = env.state.visible_device_indices("全部", "");
        assert_eq!(env.state.devices()[visible_all[0]].peer_id, p2);
        assert_eq!(env.state.devices()[visible_all[1]].name, "办公室主力机");

        // Group & keyword filtering
        assert_eq!(env.state.visible_device_indices("★ 置顶", "").len(), 1);
        assert_eq!(env.state.visible_device_indices("公司", "主力").len(), 1);
        assert_eq!(env.state.device_groups(), vec!["全部", "★ 置顶", "公司", "家用"]);

        // Toggle pin & delete
        env.state.toggle_device_pin(0).unwrap();
        assert!(env.state.devices()[0].pinned);
        let removed = env.state.delete_device(1).unwrap().unwrap();
        assert_eq!(removed.0, "家里 Mac");
        assert_eq!(env.state.devices().len(), 1);

        // Empty validation
        assert!(
            env.state
                .upsert_device(None, DeviceDraft::default())
                .is_err()
        );
    }

    #[test]
    fn allowlist_batch_parse_and_security_posture_scoring() {
        let mut env = TestEnv::new(AppConfig::default());
        let p0 = env.state.security_posture();
        assert_eq!(p0.score, 0);

        let a = sample_peer_id(21);
        let b = sample_peer_id(22);
        let added = env.state.add_allow_peers_raw(&format!(" {a}, {b}; {a} \n"));
        assert_eq!(added, 2);
        assert_eq!(env.state.allow_peers(), &[a.clone(), b.clone()]);

        env.state.draft.relay_url_str = "https://relay.example.com".to_string();
        env.state.draft.host_access_token = "host-only-token".to_string();
        let p3 = env.state.security_posture();
        assert_eq!(p3.score, 3);
        assert!(p3.has_relay && p3.has_token && p3.has_allowlist);

        assert!(env.state.remove_allow_peer(0));
        assert_eq!(env.state.allow_peers(), &[b]);
    }

    #[test]
    fn preset_token_precedence_and_target_resolution() {
        let mut env = TestEnv::new(AppConfig::default());
        let peer = sample_peer_id(33);

        env.state.apply_preset(1920, 120, 8000, false);
        assert_eq!(env.state.draft.client_fps, 60); // clamped
        assert!(env.state.dirty());

        env.state.draft.access_token_str = "global-token".to_string();
        assert_eq!(
            env.state.effective_client_token().as_deref(),
            Some("global-token")
        );
        env.state.draft.client_access_token = "client-override".to_string();
        assert_eq!(
            env.state.effective_client_token().as_deref(),
            Some("client-override")
        );

        env.state.draft.quick_target = peer.clone();
        let target = env
            .state
            .resolve_peer_target(None, Some(Duration::from_secs(5)))
            .expect("valid peer_id resolves");
        assert_eq!(target.access_token.as_deref(), Some("client-override"));
        assert_eq!(target.timeout, Some(Duration::from_secs(5)));

        let (resolved_target, spec) = env
            .state
            .build_session_spec(None, true)
            .expect("session spec builds");
        assert_eq!(resolved_target, peer);
        assert!(spec.view_only);
        assert_eq!(spec.max_width, 1920);
        assert_eq!(spec.bitrate_kbps, 8000);
    }
}
