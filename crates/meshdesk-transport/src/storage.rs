use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::config::{
    DEFAULT_MAX_LOG_FILE_BYTES, DEFAULT_MAX_SCREENSHOTS_MB, DEFAULT_MAX_TRANSFER_DIR_MB,
    DEFAULT_MAX_UPLOAD_FILE_MB, default_data_dir,
};

/// 本地截图目录默认最大保留张数。
pub const DEFAULT_MAX_SCREENSHOT_FILES: usize = 30;

/// 超大日志文件截断后保留的尾部字节数（256 KiB）。
pub const DEFAULT_LOG_TAIL_KEEP_BYTES: usize = 256 * 1024;

/// 启动清理时判定残留 `.meshdesk.part` 文件过期的默认宽限时长（1 小时）。
pub const DEFAULT_STALE_PART_AGE: Duration = Duration::from_secs(3600);

const MIB: u64 = 1024 * 1024;

/// 磁盘配额与目录布局策略。
#[derive(Debug, Clone)]
pub struct StoragePolicy {
    pub shared_dir: PathBuf,
    pub screenshots_dir: PathBuf,
    pub log_dirs: Vec<PathBuf>,
    pub max_upload_file_bytes: u64,
    pub max_shared_dir_bytes: u64,
    pub max_screenshots_bytes: u64,
    pub max_screenshot_files: usize,
    pub max_log_file_bytes: u64,
}

impl StoragePolicy {
    /// 基于标准应用数据目录与用户配置（单位 MiB）构建默认存储治理策略。
    pub fn from_mb(
        shared_dir: PathBuf,
        max_upload_file_mb: u64,
        max_shared_dir_mb: u64,
        max_screenshots_mb: u64,
    ) -> Self {
        let data_dir = default_data_dir();
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut log_dirs = vec![data_dir.join("logs")];
        #[cfg(target_os = "macos")]
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            log_dirs.push(
                PathBuf::from(home)
                    .join("Library")
                    .join("Logs")
                    .join("meshdesk"),
            );
        }

        Self {
            shared_dir,
            screenshots_dir: data_dir.join("screenshots"),
            log_dirs,
            max_upload_file_bytes: max_upload_file_mb.clamp(1, 4096) * MIB,
            max_shared_dir_bytes: max_shared_dir_mb.clamp(16, 16384) * MIB,
            max_screenshots_bytes: max_screenshots_mb.clamp(10, 4096) * MIB,
            max_screenshot_files: DEFAULT_MAX_SCREENSHOT_FILES,
            max_log_file_bytes: DEFAULT_MAX_LOG_FILE_BYTES,
        }
    }

    /// 仅面向截图裁剪场景的轻量策略构造（使用默认共享目录配额）。
    pub fn for_screenshots(max_screenshots_mb: u64) -> Self {
        Self::from_mb(
            default_data_dir().join("meshdesk-shared"),
            DEFAULT_MAX_UPLOAD_FILE_MB,
            DEFAULT_MAX_TRANSFER_DIR_MB,
            max_screenshots_mb,
        )
    }

    /// 仅面向 Host 上传配额校验场景的轻量策略构造。
    pub fn for_shared_dir(
        shared_dir: PathBuf,
        max_upload_file_mb: u64,
        max_shared_dir_mb: u64,
    ) -> Self {
        Self::from_mb(
            shared_dir,
            max_upload_file_mb,
            max_shared_dir_mb,
            DEFAULT_MAX_SCREENSHOTS_MB,
        )
    }
}

/// 清理模式：启动时保留 1 小时内活跃分片，手动清理立即清除所有残留分片。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HygieneMode {
    Startup,
    Manual,
}

/// 磁盘占用统计快照。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StorageUsage {
    pub shared_dir_bytes: u64,
    pub screenshots_bytes: u64,
}

/// 磁盘清理执行回执。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HygieneReport {
    pub removed_part_files: usize,
    pub pruned_screenshots: usize,
    pub truncated_logs: usize,
    pub reclaimed_bytes: u64,
}

impl HygieneReport {
    pub fn total_actions(&self) -> usize {
        self.removed_part_files + self.pruned_screenshots + self.truncated_logs
    }
}

/// 统一收敛共享目录、截图目录与日志目录的磁盘配额校验、占用统计与清理治理深模块。
#[derive(Debug, Clone)]
pub struct StorageGovernance {
    policy: StoragePolicy,
}

impl StorageGovernance {
    pub fn new(policy: StoragePolicy) -> Self {
        Self { policy }
    }

    pub fn policy(&self) -> &StoragePolicy {
        &self.policy
    }

    pub fn shared_dir(&self) -> &Path {
        &self.policy.shared_dir
    }

    pub fn screenshots_dir(&self) -> &Path {
        &self.policy.screenshots_dir
    }

    /// 统计共享目录与截图目录当前占用的总字节数。
    pub fn usage(&self) -> StorageUsage {
        StorageUsage {
            shared_dir_bytes: dir_total_bytes(&self.policy.shared_dir),
            screenshots_bytes: dir_total_bytes(&self.policy.screenshots_dir),
        }
    }

    /// 校验即将写入共享目录的新文件是否满足单文件上限与目录总配额。
    pub fn check_upload_quota(&self, incoming_bytes: u64) -> Result<(), String> {
        if incoming_bytes > self.policy.max_upload_file_bytes {
            return Err(format!(
                "文件超过单文件上传上限（{} MiB）",
                self.policy.max_upload_file_bytes / MIB
            ));
        }
        let cur_dir_bytes = dir_total_bytes(&self.policy.shared_dir);
        if cur_dir_bytes.saturating_add(incoming_bytes) > self.policy.max_shared_dir_bytes {
            return Err(format!(
                "共享目录磁盘配额不足（配额 {} MiB，当前已用 {} MiB）",
                self.policy.max_shared_dir_bytes / MIB,
                cur_dir_bytes / MIB
            ));
        }
        Ok(())
    }

    /// 按总字节配额与最大张数裁剪本地 `.bmp` 截图，返回 `(删除张数, 释放字节数)`。
    pub fn prune_screenshots(&self) -> (usize, u64) {
        prune_dir_to_budget(
            &self.policy.screenshots_dir,
            ".bmp",
            self.policy.max_screenshots_bytes,
            self.policy.max_screenshot_files,
        )
    }

    /// 执行完整磁盘治理：清理残留 `.meshdesk.part` 分片、按配额裁剪截图、截断超大后台日志。
    pub fn run_hygiene(&self, mode: HygieneMode) -> HygieneReport {
        let part_age = match mode {
            HygieneMode::Startup => DEFAULT_STALE_PART_AGE,
            HygieneMode::Manual => Duration::ZERO,
        };
        let (removed_part_files, part_bytes) =
            cleanup_stale_part_files(&self.policy.shared_dir, part_age);
        let (pruned_screenshots, shot_bytes) = self.prune_screenshots();

        let mut truncated_logs = 0usize;
        let mut log_bytes = 0u64;
        for log_dir in &self.policy.log_dirs {
            let (count, reclaimed) =
                truncate_oversized_logs(log_dir, self.policy.max_log_file_bytes);
            truncated_logs += count;
            log_bytes = log_bytes.saturating_add(reclaimed);
        }

        HygieneReport {
            removed_part_files,
            pruned_screenshots,
            truncated_logs,
            reclaimed_bytes: part_bytes
                .saturating_add(shot_bytes)
                .saturating_add(log_bytes),
        }
    }
}

fn dir_total_bytes(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.flatten() {
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn cleanup_stale_part_files(dir: &Path, max_age: Duration) -> (usize, u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let now = SystemTime::now();
    let mut removed = 0usize;
    let mut reclaimed = 0u64;
    for entry in rd.flatten() {
        let path = entry.path();
        let is_part = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".meshdesk.part"));
        if !is_part {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let stale = if max_age.is_zero() {
            true
        } else {
            meta.modified()
                .ok()
                .and_then(|mtime| now.duration_since(mtime).ok())
                .is_some_and(|age| age >= max_age)
        };
        if stale && std::fs::remove_file(&path).is_ok() {
            removed += 1;
            reclaimed = reclaimed.saturating_add(meta.len());
        }
    }
    (removed, reclaimed)
}

fn prune_dir_to_budget(dir: &Path, suffix: &str, max_bytes: u64, max_files: usize) -> (usize, u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut items: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total = 0u64;
    for entry in rd.flatten() {
        let path = entry.path();
        let matched = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(suffix));
        if !matched {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let len = meta.len();
            total = total.saturating_add(len);
            items.push((mtime, len, path));
        }
    }

    if total <= max_bytes && items.len() <= max_files {
        return (0, 0);
    }

    items.sort_by_key(|(mtime, _, _)| *mtime);
    let mut remaining_files = items.len();
    let mut removed = 0usize;
    let mut reclaimed = 0u64;
    for (_, len, path) in items {
        if total <= max_bytes && remaining_files <= max_files {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
            remaining_files = remaining_files.saturating_sub(1);
            removed += 1;
            reclaimed = reclaimed.saturating_add(len);
        }
    }
    (removed, reclaimed)
}

fn truncate_oversized_logs(log_dir: &Path, max_file_bytes: u64) -> (usize, u64) {
    let Ok(rd) = std::fs::read_dir(log_dir) else {
        return (0, 0);
    };
    let mut truncated = 0usize;
    let mut reclaimed = 0u64;
    for entry in rd.flatten() {
        let path = entry.path();
        let is_log = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".log"));
        if !is_log {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
            && meta.len() > max_file_bytes
        {
            let orig_len = meta.len();
            if let Ok(bytes) = std::fs::read(&path) {
                let start = bytes.len().saturating_sub(DEFAULT_LOG_TAIL_KEEP_BYTES);
                let tail = &bytes[start..];
                if std::fs::write(&path, tail).is_ok() {
                    truncated += 1;
                    reclaimed = reclaimed.saturating_add(orig_len.saturating_sub(tail.len() as u64));
                }
            }
        }
    }
    (truncated, reclaimed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn make_temp_policy(tag: &str) -> (PathBuf, StoragePolicy) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "meshdesk-storage-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let shared = root.join("shared");
        let shots = root.join("screenshots");
        let logs = root.join("logs");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(&shots).unwrap();
        std::fs::create_dir_all(&logs).unwrap();

        let policy = StoragePolicy {
            shared_dir: shared,
            screenshots_dir: shots,
            log_dirs: vec![logs],
            max_upload_file_bytes: 2 * MIB,
            max_shared_dir_bytes: 3 * MIB,
            max_screenshots_bytes: 500,
            max_screenshot_files: 2,
            max_log_file_bytes: 300 * 1024,
        };
        (root, policy)
    }

    #[test]
    fn check_upload_quota_enforces_single_file_and_dir_budget() {
        let (root, policy) = make_temp_policy("quota");
        std::fs::write(policy.shared_dir.join("existing.bin"), vec![1u8; 2 * MIB as usize])
            .unwrap();
        let gov = StorageGovernance::new(policy);

        assert!(gov.check_upload_quota(MIB).is_ok());
        assert!(
            gov.check_upload_quota(2 * MIB + 1)
                .unwrap_err()
                .contains("单文件上传上限")
        );
        assert!(
            gov.check_upload_quota(MIB + 1)
                .unwrap_err()
                .contains("磁盘配额不足")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hygiene_cleans_parts_prunes_screenshots_and_truncates_logs_with_report() {
        let (root, policy) = make_temp_policy("hygiene");

        // 1) Stale .part file
        std::fs::write(policy.shared_dir.join("abort.zip.meshdesk.part"), vec![0u8; 4096])
            .unwrap();
        std::fs::write(policy.shared_dir.join("keep.txt"), b"hello").unwrap();

        // 2) 3 screenshots exceeding max_screenshot_files=2
        for idx in 0..3 {
            std::fs::write(
                policy.screenshots_dir.join(format!("shot-{idx}.bmp")),
                vec![7u8; 100],
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }

        // 3) Oversized log (> 300 KiB)
        let log_path = policy.log_dirs[0].join("daemon.log");
        let log_size = 400 * 1024;
        std::fs::write(&log_path, vec![b'a'; log_size]).unwrap();

        let gov = StorageGovernance::new(policy.clone());
        let report = gov.run_hygiene(HygieneMode::Manual);

        assert_eq!(report.removed_part_files, 1);
        assert_eq!(report.pruned_screenshots, 1);
        assert_eq!(report.truncated_logs, 1);
        assert_eq!(
            report.reclaimed_bytes,
            4096 + 100 + (log_size - DEFAULT_LOG_TAIL_KEEP_BYTES) as u64
        );
        assert!(policy.shared_dir.join("keep.txt").exists());
        assert!(!policy.shared_dir.join("abort.zip.meshdesk.part").exists());
        assert_eq!(
            std::fs::metadata(&log_path).unwrap().len(),
            DEFAULT_LOG_TAIL_KEEP_BYTES as u64
        );

        let usage = gov.usage();
        assert_eq!(usage.shared_dir_bytes, 5);
        assert_eq!(usage.screenshots_bytes, 200);

        let _ = std::fs::remove_dir_all(&root);
    }
}
