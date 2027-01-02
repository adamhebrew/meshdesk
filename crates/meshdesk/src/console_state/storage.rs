use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use iroh::RelayUrl;
use meshdesk_transport::{
    config::resolve_data_path,
    identity::resolve_peer_alias,
    storage::{HygieneMode, StorageGovernance, StoragePolicy},
};

use crate::remote_client::PeerTarget;
use crate::runtime_config::{DEFAULT_TRANSFER_DIR, RemoteSessionSpec, build_session_spec_from_app};

use super::{CleanupOutcome, ConsoleState, FileRow, format_bytes, parse_target_auto};

impl ConsoleState {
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
        let resolved_target = match resolve_peer_alias(&target, &self.devices)? {
            Some(dev) => dev.peer_id.clone(),
            None => target,
        };
        let relay = self.effective_relay_url()?;
        let (_, addr) = parse_target_auto(&resolved_target, relay.as_ref())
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
