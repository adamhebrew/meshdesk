mod file_transfer;
mod iroh_client;
#[cfg(test)]
mod tests;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use iroh::EndpointAddr;
use meshdesk_proto::{MAX_FILE_PATH_DEPTH, sanitize_relative_path};
use meshdesk_transport::path::PathSnapshot;

pub use iroh_client::IrohRemoteClient;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type ProgressCallback = Arc<dyn Fn(TransferProgress) + Send + Sync>;

/// 面向远端 Peer 的单次或会话级调用目标与约束。
#[derive(Debug, Clone)]
pub struct PeerTarget {
    pub addr: EndpointAddr,
    pub access_token: Option<String>,
    pub timeout: Option<Duration>,
}

/// 远端共享目录中的单个文件条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFileItem {
    pub name: String,
    pub size: u64,
}

/// 远端共享目录列举结果。
#[derive(Debug, Clone)]
pub struct RemoteDirListing {
    pub dir: String,
    pub files: Vec<RemoteFileItem>,
    pub path: PathSnapshot,
}

/// 上传或下载过程中的实时进度快照。
#[derive(Debug, Clone, Copy)]
pub struct TransferProgress {
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub elapsed: Duration,
}

/// 下载文件时的本地落盘目标策略。
#[derive(Debug, Clone)]
pub enum PullDestination {
    /// 写入指定目录，并强制清洗远端返回的文件名以防止路径穿越。
    IntoDir(PathBuf),
    /// 写入调用方显式指定的完整本地路径（如 CLI `--out`）。
    ExactPath(PathBuf),
}

/// 上传或下载完成后的校验回执。
#[derive(Debug, Clone)]
pub struct TransferReceipt {
    pub filename: String,
    pub saved_path: Option<PathBuf>,
    pub bytes: u64,
    pub resumed_bytes: u64,
    pub crc32: u32,
    pub elapsed: Duration,
    pub path: PathSnapshot,
}

/// 单文件或递归目录批量上传回执。
#[derive(Debug, Clone)]
pub struct BatchTransferReceipt {
    pub files_transferred: usize,
    pub total_bytes: u64,
    pub resumed_bytes: u64,
    pub elapsed: Duration,
}

/// 根据当前活跃远控视频通道的 RTT 动态计算文件分块（64 KiB）节流间隔，
/// 防止大文件传输在高延迟或中继链路上抢占视频帧与键鼠输入带宽。
pub fn compute_pacing_delay(video_rtt_ms: u32) -> Duration {
    match video_rtt_ms {
        0..50 => Duration::ZERO,
        50..100 => Duration::from_millis(2),
        100..200 => Duration::from_millis(8),
        _ => Duration::from_millis(20),
    }
}

/// 递归枚举本地目录中的所有常规文件（跳过符号链接，限制嵌套深度），
/// 返回 `(本地绝对路径, 规范化 POSIX 相对目标路径)` 列表。
pub fn collect_directory_files(root: &Path) -> Result<Vec<(PathBuf, String)>> {
    if !root.is_dir() {
        bail!("{} 不是目录", root.display());
    }
    let root_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .context("无效的本地目录名")?
        .to_string();
    let mut results = Vec::new();
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root.to_path_buf(), root_name, 1)];

    while let Some((dir, prefix, depth)) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .with_context(|| format!("无法读取本地目录 {}", dir.display()))?;
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(String::from) else {
                continue;
            };
            if name.ends_with(".meshdesk.part") {
                continue;
            }
            let rel = format!("{prefix}/{name}");
            if ft.is_file() {
                let safe_rel = sanitize_relative_path(&rel).map_err(anyhow::Error::msg)?;
                results.push((entry.path(), safe_rel));
            } else if ft.is_dir() && depth < MAX_FILE_PATH_DEPTH {
                stack.push((entry.path(), rel, depth + 1));
            }
        }
    }

    results.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(results)
}

/// 单次连通性探测样本。
#[derive(Debug, Clone)]
pub struct ProbeSample {
    pub seq: u64,
    pub payload: String,
    pub rtt: Duration,
    pub path: PathSnapshot,
    pub host_note: String,
}

/// 复用同一条 QUIC 控制连接与双向流的持续探测会话，用于观测 NAT 打洞升级（Relay -> Direct）。
pub trait ProbeSession: Send {
    fn initial_path(&self) -> PathSnapshot;
    fn ping<'a>(&'a mut self, payload: &'a str) -> BoxFuture<'a, Result<ProbeSample>>;
    fn close(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// 面向 Peer 执行文件传输与连通性探测的操作层 Seam。
///
/// 生产环境使用 [`IrohRemoteClient`]，测试调用方（GUI/CLI）时可替换为内存 fake adapter。
pub trait RemoteClient: Send + Sync {
    fn list_files<'a>(&'a self, target: &'a PeerTarget) -> BoxFuture<'a, Result<RemoteDirListing>>;

    fn push_file<'a>(
        &'a self,
        target: &'a PeerTarget,
        local_path: &'a Path,
        remote_name: Option<&'a str>,
        on_progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, Result<TransferReceipt>>;

    fn pull_file<'a>(
        &'a self,
        target: &'a PeerTarget,
        remote_name: &'a str,
        dest: PullDestination,
        on_progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, Result<TransferReceipt>>;

    fn open_probe<'a>(
        &'a self,
        target: &'a PeerTarget,
    ) -> BoxFuture<'a, Result<Box<dyn ProbeSession>>>;

    /// 上传本地文件或递归上传整个目录（自动跳过符号链接并汇总进度）。
    fn push_path<'a>(
        &'a self,
        target: &'a PeerTarget,
        local_path: &'a Path,
        remote_name: Option<&'a str>,
        on_progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, Result<BatchTransferReceipt>> {
        Box::pin(async move {
            let batch_start = Instant::now();
            if local_path.is_dir() {
                let files = collect_directory_files(local_path)?;
                if files.is_empty() {
                    bail!("目录 {} 中没有可上传的文件", local_path.display());
                }
                let grand_total: u64 = files
                    .iter()
                    .filter_map(|(p, _)| std::fs::metadata(p).ok().map(|m| m.len()))
                    .sum();
                let mut done_before = 0u64;
                let mut total_resumed = 0u64;
                let mut count = 0usize;
                for (file_path, rel_name) in files {
                    let per_file_cb = on_progress.as_ref().map(|cb| {
                        let cb = Arc::clone(cb);
                        let base = done_before;
                        Arc::new(move |p: TransferProgress| {
                            cb(TransferProgress {
                                transferred_bytes: (base + p.transferred_bytes).min(grand_total),
                                total_bytes: grand_total,
                                elapsed: batch_start.elapsed(),
                            });
                        }) as ProgressCallback
                    });
                    let receipt = self
                        .push_file(target, &file_path, Some(&rel_name), per_file_cb)
                        .await?;
                    done_before += receipt.bytes;
                    total_resumed += receipt.resumed_bytes;
                    count += 1;
                }
                Ok(BatchTransferReceipt {
                    files_transferred: count,
                    total_bytes: done_before,
                    resumed_bytes: total_resumed,
                    elapsed: batch_start.elapsed(),
                })
            } else {
                let receipt = self
                    .push_file(target, local_path, remote_name, on_progress)
                    .await?;
                Ok(BatchTransferReceipt {
                    files_transferred: 1,
                    total_bytes: receipt.bytes,
                    resumed_bytes: receipt.resumed_bytes,
                    elapsed: receipt.elapsed,
                })
            }
        })
    }

    fn ping_once<'a>(
        &'a self,
        target: &'a PeerTarget,
        payload: &'a str,
    ) -> BoxFuture<'a, Result<ProbeSample>> {
        Box::pin(async move {
            let mut session = self.open_probe(target).await?;
            let res = session.ping(payload).await;
            session.close().await;
            res
        })
    }
}
