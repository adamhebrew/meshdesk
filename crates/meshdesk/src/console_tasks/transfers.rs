use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::Instant;

use anyhow::{Result, bail};

use crate::console_state::format_bytes;
use crate::remote_client::{PeerTarget, ProgressCallback, PullDestination, TransferProgress};

use super::{AsyncEvent, ConsoleTaskCoordinator, RepaintHook, TransferRecord};

fn make_progress_cb(
    verb: &'static str,
    name: String,
    tx: mpsc::Sender<AsyncEvent>,
    repaint: RepaintHook,
) -> ProgressCallback {
    Arc::new(move |p: TransferProgress| {
        let mbps = (p.transferred_bytes as f64 / (1024.0 * 1024.0))
            / p.elapsed.as_secs_f64().max(0.001);
        let _ = tx.send(AsyncEvent::TransferProgress {
            transferred_bytes: p.transferred_bytes,
            total_bytes: p.total_bytes,
            status: format!(
                "正在{verb}：{name}（{} / {} · {mbps:.2} MiB/s）",
                format_bytes(p.transferred_bytes),
                format_bytes(p.total_bytes),
            ),
        });
        repaint();
    })
}

impl ConsoleTaskCoordinator {
    pub fn start_pull_file(
        &mut self,
        target: PeerTarget,
        remote_name: String,
        dest_dir: PathBuf,
        repaint: RepaintHook,
    ) -> Result<()> {
        if self.transfer_busy {
            bail!("当前已有文件传输任务正在进行，请稍候");
        }
        let _ = std::fs::create_dir_all(&dest_dir);

        self.transfer_busy = true;
        self.transfer_progress = Some((0, 0));
        self.transfer_status = format!("正在下载：{remote_name} ...");

        let client = Arc::clone(&self.remote_client);
        let tx = self.ev_tx.clone();

        self.rt_handle.spawn(async move {
            let start = Instant::now();
            let on_progress = make_progress_cb(
                "下载",
                remote_name.clone(),
                tx.clone(),
                Arc::clone(&repaint),
            );
            let res = client
                .pull_file(
                    &target,
                    &remote_name,
                    PullDestination::IntoDir(dest_dir),
                    Some(on_progress),
                )
                .await;

            let ev = match res {
                Ok(receipt) => {
                    let elapsed = receipt.elapsed.as_secs_f64().max(0.001);
                    let mbps = (receipt.bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                    let saved = receipt
                        .saved_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| receipt.filename.clone());
                    let resume_tag = if receipt.resumed_bytes > 0 {
                        " · 断点续传"
                    } else {
                        ""
                    };
                    AsyncEvent::TransferDone {
                        record: TransferRecord {
                            is_upload: false,
                            filename: remote_name.clone(),
                            bytes: receipt.bytes,
                            elapsed_secs: elapsed,
                            ok: true,
                            detail: format!(
                                "{mbps:.2} MiB/s · CRC32 {:08x}{resume_tag}",
                                receipt.crc32
                            ),
                        },
                        notice: (
                            format!("下载完成：{remote_name}（已保存至 {saved}{resume_tag}）"),
                            false,
                        ),
                    }
                }
                Err(err) => AsyncEvent::TransferDone {
                    record: TransferRecord {
                        is_upload: false,
                        filename: remote_name.clone(),
                        bytes: 0,
                        elapsed_secs: start.elapsed().as_secs_f64().max(0.001),
                        ok: false,
                        detail: err.to_string(),
                    },
                    notice: (format!("下载 {remote_name} 失败：{err}"), true),
                },
            };
            let _ = tx.send(ev);
            repaint();
        });
        Ok(())
    }

    pub fn start_push_file(
        &mut self,
        target: PeerTarget,
        local_path: PathBuf,
        repaint: RepaintHook,
    ) -> Result<()> {
        if self.transfer_busy {
            bail!("当前已有文件传输任务正在进行，请稍候");
        }
        let filename = match local_path.file_name().and_then(|n| n.to_str()) {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => bail!("无效的本地文件路径"),
        };

        self.transfer_busy = true;
        self.transfer_progress = Some((0, 0));
        self.transfer_status = format!("正在上传：{filename} ...");

        let client = Arc::clone(&self.remote_client);
        let tx = self.ev_tx.clone();

        self.rt_handle.spawn(async move {
            let start = Instant::now();
            let on_progress = make_progress_cb(
                "上传",
                filename.clone(),
                tx.clone(),
                Arc::clone(&repaint),
            );
            let ev = if local_path.is_dir() {
                match client
                    .push_path(&target, &local_path, None, Some(on_progress))
                    .await
                {
                    Ok(batch) => {
                        let elapsed = batch.elapsed.as_secs_f64().max(0.001);
                        let mbps = (batch.total_bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                        AsyncEvent::TransferDone {
                            record: TransferRecord {
                                is_upload: true,
                                filename: format!("{filename}/ ({}个文件)", batch.files_transferred),
                                bytes: batch.total_bytes,
                                elapsed_secs: elapsed,
                                ok: true,
                                detail: format!("{mbps:.2} MiB/s · 目录递归上传"),
                            },
                            notice: (
                                format!(
                                    "目录上传完成：{filename}（{} 个文件，{}）",
                                    batch.files_transferred,
                                    format_bytes(batch.total_bytes)
                                ),
                                false,
                            ),
                        }
                    }
                    Err(err) => AsyncEvent::TransferDone {
                        record: TransferRecord {
                            is_upload: true,
                            filename: filename.clone(),
                            bytes: 0,
                            elapsed_secs: start.elapsed().as_secs_f64().max(0.001),
                            ok: false,
                            detail: err.to_string(),
                        },
                        notice: (format!("上传目录 {filename} 失败：{err}"), true),
                    },
                }
            } else {
                match client
                    .push_file(&target, &local_path, None, Some(on_progress))
                    .await
                {
                    Ok(receipt) => {
                        let elapsed = receipt.elapsed.as_secs_f64().max(0.001);
                        let mbps = (receipt.bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                        let resume_tag = if receipt.resumed_bytes > 0 {
                            " · 断点续传"
                        } else {
                            ""
                        };
                        AsyncEvent::TransferDone {
                            record: TransferRecord {
                                is_upload: true,
                                filename: filename.clone(),
                                bytes: receipt.bytes,
                                elapsed_secs: elapsed,
                                ok: true,
                                detail: format!(
                                    "{mbps:.2} MiB/s · CRC32 {:08x}{resume_tag}",
                                    receipt.crc32
                                ),
                            },
                            notice: (
                                format!(
                                    "上传完成：{filename}（{}{resume_tag}）",
                                    format_bytes(receipt.bytes)
                                ),
                                false,
                            ),
                        }
                    }
                    Err(err) => AsyncEvent::TransferDone {
                        record: TransferRecord {
                            is_upload: true,
                            filename: filename.clone(),
                            bytes: 0,
                            elapsed_secs: start.elapsed().as_secs_f64().max(0.001),
                            ok: false,
                            detail: err.to_string(),
                        },
                        notice: (format!("上传 {filename} 失败：{err}"), true),
                    },
                }
            };
            let _ = tx.send(ev);
            repaint();
        });
        Ok(())
    }
}
