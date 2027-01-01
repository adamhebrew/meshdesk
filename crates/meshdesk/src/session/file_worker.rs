//! 同进程多标签文件传输后台调度器（复用共享 `iroh::Endpoint` 与 `IrohRemoteClient`）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::Duration;

use iroh::Endpoint;
use meshdesk_transport::path::ActivePathKind;
use tokio::runtime::Handle as TokioHandle;

use crate::console_tasks::RepaintHook;
use crate::remote_client::{
    IrohRemoteClient, PeerTarget, ProgressCallback, PullDestination, RemoteClient, TransferProgress,
};
use crate::state::session::{FileTransferProgress, LinkPathKind, RemoteFileRow, SessionId};

/// 进度回调 UI 刷新最小节流间隔（避免高频分块重绘抢占主线程）。
const PROGRESS_EMIT_INTERVAL_MS: u64 = 100;

/// 后台文件传输任务推送给主 UI 线程的事件。
#[derive(Debug, Clone)]
pub enum FileSessionEvent {
    Listed {
        session_id: SessionId,
        dir: String,
        files: Vec<RemoteFileRow>,
        path: LinkPathKind,
    },
    Progress {
        session_id: SessionId,
        progress: FileTransferProgress,
    },
    Completed {
        session_id: SessionId,
        summary: String,
        refresh_list: bool,
        path: Option<LinkPathKind>,
    },
    Failed {
        session_id: SessionId,
        message: String,
    },
}

/// 统一调度同进程文件传输标签页的异步 `ALPN_FILE` 任务。
pub struct FileSessionManager {
    client: Arc<IrohRemoteClient>,
    rt_handle: TokioHandle,
    repaint: RepaintHook,
    ev_tx: std_mpsc::Sender<FileSessionEvent>,
    ev_rx: std_mpsc::Receiver<FileSessionEvent>,
}

impl FileSessionManager {
    pub fn new(endpoint: Endpoint, rt_handle: TokioHandle, repaint: RepaintHook) -> Self {
        let (ev_tx, ev_rx) = std_mpsc::channel();
        Self {
            client: Arc::new(IrohRemoteClient::new(endpoint)),
            rt_handle,
            repaint,
            ev_tx,
            ev_rx,
        }
    }

    /// 异步列举远端共享目录文件。
    pub fn list_remote(&self, session_id: SessionId, target: PeerTarget) {
        let client = Arc::clone(&self.client);
        let tx = self.ev_tx.clone();
        let repaint = Arc::clone(&self.repaint);
        self.rt_handle.spawn(async move {
            match client.list_files(&target).await {
                Ok(listing) => {
                    let files = listing
                        .files
                        .into_iter()
                        .map(|f| RemoteFileRow {
                            name: f.name,
                            size: f.size,
                        })
                        .collect();
                    let _ = tx.send(FileSessionEvent::Listed {
                        session_id,
                        dir: listing.dir,
                        files,
                        path: map_path_kind(listing.path.kind),
                    });
                }
                Err(err) => {
                    let _ = tx.send(FileSessionEvent::Failed {
                        session_id,
                        message: format!("列举远端目录失败：{err}"),
                    });
                }
            }
            (repaint)();
        });
    }

    /// 异步上传本地文件或目录至远端共享目录（自动续传与进度节流回报）。
    pub fn push_path(&self, session_id: SessionId, target: PeerTarget, local_path: PathBuf) {
        let client = Arc::clone(&self.client);
        let tx = self.ev_tx.clone();
        let repaint = Arc::clone(&self.repaint);
        let label = local_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("文件")
            .to_string();
        let progress_cb = make_throttled_progress_cb(
            session_id,
            format!("上传 {label}"),
            tx.clone(),
            Arc::clone(&repaint),
        );
        self.rt_handle.spawn(async move {
            match client
                .push_path(&target, &local_path, None, Some(progress_cb))
                .await
            {
                Ok(receipt) => {
                    let secs = receipt.elapsed.as_secs_f64().max(0.001);
                    let mbps = (receipt.total_bytes as f64 / (1024.0 * 1024.0)) / secs;
                    let summary = format!(
                        "上传完成：{} 个文件（{} 字节，{:.2} MiB/s）",
                        receipt.files_transferred, receipt.total_bytes, mbps
                    );
                    let _ = tx.send(FileSessionEvent::Completed {
                        session_id,
                        summary,
                        refresh_list: true,
                        path: None,
                    });
                }
                Err(err) => {
                    let _ = tx.send(FileSessionEvent::Failed {
                        session_id,
                        message: format!("上传失败：{err}"),
                    });
                }
            }
            (repaint)();
        });
    }

    /// 异步从远端共享目录下载指定文件到本地目录（自动断点续传 + CRC32 校验）。
    pub fn pull_file(
        &self,
        session_id: SessionId,
        target: PeerTarget,
        remote_name: String,
        dest_dir: PathBuf,
    ) {
        let client = Arc::clone(&self.client);
        let tx = self.ev_tx.clone();
        let repaint = Arc::clone(&self.repaint);
        let progress_cb = make_throttled_progress_cb(
            session_id,
            format!("下载 {remote_name}"),
            tx.clone(),
            Arc::clone(&repaint),
        );
        self.rt_handle.spawn(async move {
            match client
                .pull_file(
                    &target,
                    &remote_name,
                    PullDestination::IntoDir(dest_dir),
                    Some(progress_cb),
                )
                .await
            {
                Ok(receipt) => {
                    let saved = receipt
                        .saved_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| receipt.filename.clone());
                    let summary = format!(
                        "下载完成：{}（{} 字节，CRC32 {:08x}）",
                        saved, receipt.bytes, receipt.crc32
                    );
                    let _ = tx.send(FileSessionEvent::Completed {
                        session_id,
                        summary,
                        refresh_list: false,
                        path: Some(map_path_kind(receipt.path.kind)),
                    });
                }
                Err(err) => {
                    let _ = tx.send(FileSessionEvent::Failed {
                        session_id,
                        message: format!("下载失败：{err}"),
                    });
                }
            }
            (repaint)();
        });
    }

    /// 非阻塞排空所有已完成的后台文件传输事件。
    pub fn drain_events(&self) -> Vec<FileSessionEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.ev_rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

fn make_throttled_progress_cb(
    session_id: SessionId,
    label: String,
    tx: std_mpsc::Sender<FileSessionEvent>,
    repaint: RepaintHook,
) -> ProgressCallback {
    let last_emit_ms = Arc::new(AtomicU64::new(0));
    Arc::new(move |p: TransferProgress| {
        let now_ms = p.elapsed.as_millis().min(u64::MAX as u128) as u64;
        let done = p.total_bytes > 0 && p.transferred_bytes >= p.total_bytes;
        let prev = last_emit_ms.load(Ordering::Relaxed);
        if should_emit_progress(prev, now_ms, done) {
            last_emit_ms.store(now_ms, Ordering::Relaxed);
            let _ = tx.send(FileSessionEvent::Progress {
                session_id,
                progress: FileTransferProgress {
                    label: label.clone(),
                    transferred_bytes: p.transferred_bytes,
                    total_bytes: p.total_bytes,
                },
            });
            (repaint)();
        }
    })
}

pub(crate) fn should_emit_progress(prev_ms: u64, now_ms: u64, done: bool) -> bool {
    done || prev_ms == 0 || now_ms.saturating_sub(prev_ms) >= PROGRESS_EMIT_INTERVAL_MS
}

pub(crate) fn map_path_kind(kind: ActivePathKind) -> LinkPathKind {
    match kind {
        ActivePathKind::Direct => LinkPathKind::DirectP2p,
        ActivePathKind::Relay => LinkPathKind::Relay,
        ActivePathKind::Unknown => LinkPathKind::Connecting,
    }
}

/// 供上层构建 `PeerTarget` 时的默认文件传输超时（大文件可由流持续保活，此处用于连接建立阶段）。
pub const DEFAULT_FILE_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_throttle_emits_first_periodic_and_final_updates() {
        assert!(should_emit_progress(0, 10, false));
        assert!(!should_emit_progress(10, 80, false));
        assert!(should_emit_progress(10, 110, false));
        assert!(should_emit_progress(10, 50, true));
    }

    #[test]
    fn map_path_kind_translates_transport_variants() {
        assert_eq!(map_path_kind(ActivePathKind::Direct), LinkPathKind::DirectP2p);
        assert_eq!(map_path_kind(ActivePathKind::Relay), LinkPathKind::Relay);
        assert_eq!(map_path_kind(ActivePathKind::Unknown), LinkPathKind::Connecting);
    }
}
