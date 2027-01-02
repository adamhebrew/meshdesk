use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use meshdesk_proto::{
    Crc32, FILE_CHUNK_SIZE, FileRequest, FileResponse, read_frame, sanitize_relative_path,
    write_frame,
};
use meshdesk_transport::path::inspect_active_path;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use super::iroh_client::{IrohRemoteClient, with_optional_timeout};
use super::{PeerTarget, ProgressCallback, PullDestination, TransferProgress, TransferReceipt};

async fn replace_file_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    if let Err(err) = tokio::fs::rename(src, dst).await {
        if dst.exists() && tokio::fs::remove_file(dst).await.is_ok() {
            return tokio::fs::rename(src, dst).await;
        }
        return Err(err);
    }
    #[cfg(not(windows))]
    tokio::fs::rename(src, dst).await?;
    Ok(())
}

pub(crate) async fn push_file_impl(
    client: &IrohRemoteClient,
    target: &PeerTarget,
    local_path: &Path,
    remote_name: Option<&str>,
    on_progress: Option<ProgressCallback>,
) -> Result<TransferReceipt> {
    let mut file = tokio::fs::File::open(local_path)
        .await
        .with_context(|| format!("无法打开本地文件 {}", local_path.display()))?;
    let meta = file.metadata().await?;
    if !meta.is_file() {
        bail!("{} 不是常规文件", local_path.display());
    }
    let total_size = meta.len();
    let filename = match remote_name {
        Some(name) if !name.trim().is_empty() => name.trim().replace('\\', "/"),
        _ => local_path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .context("无效的本地文件名")?
            .to_string(),
    };

    // 仅对建连与握手阶段施加超时，避免大文件传输超过 20 秒被误杀
    let (conn, path, mut send, mut recv, resume_offset) =
        with_optional_timeout(target.timeout, "上传文件握手超时", async {
            let conn = client.connect_file_service(target).await?;
            let path = inspect_active_path(&conn);
            let (mut send, mut recv) = conn.open_bi().await.context("打开文件通道失败")?;
            write_frame(
                &mut send,
                &FileRequest::Push {
                    filename: filename.clone(),
                    size: total_size,
                    access_token: target.access_token.clone(),
                    resume: true,
                },
            )
            .await?;
            let resume_offset = match read_frame::<_, FileResponse>(&mut recv).await? {
                Some(FileResponse::Ready) => 0,
                Some(FileResponse::ResumeReady { offset }) => {
                    if offset > total_size {
                        bail!("远端返回非法续传偏移：{offset}/{total_size}");
                    }
                    offset
                }
                Some(FileResponse::Error { message }) => bail!("远端拒绝上传：{message}"),
                other => bail!("收到非预期响应：{other:?}"),
            };
            Ok((conn, path, send, recv, resume_offset))
        })
        .await?;
        if resume_offset > 0 {
            file.seek(std::io::SeekFrom::Start(resume_offset)).await?;
        }

        let start = Instant::now();
        let mut last_report = Instant::now();
        let mut buf = vec![0u8; FILE_CHUNK_SIZE];
        let mut sent = 0u64;
        let mut hasher = Crc32::new();

        if let Some(cb) = &on_progress {
            cb(TransferProgress {
                transferred_bytes: resume_offset,
                total_bytes: total_size,
                elapsed: Duration::ZERO,
            });
        }

        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            send.write_all(&buf[..n]).await?;
            hasher.update(&buf[..n]);
            sent += n as u64;

            let delay = client.pacing_delay();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }

            if let Some(cb) = &on_progress
                && last_report.elapsed() >= Duration::from_millis(150)
            {
                cb(TransferProgress {
                    transferred_bytes: resume_offset + sent,
                    total_bytes: total_size,
                    elapsed: start.elapsed(),
                });
                last_report = Instant::now();
            }
        }
        let _ = send.finish();
        let local_crc = hasher.finalize();

        if let Some(cb) = &on_progress {
            cb(TransferProgress {
                transferred_bytes: resume_offset + sent,
                total_bytes: total_size,
                elapsed: start.elapsed(),
            });
        }

        let result = match read_frame::<_, FileResponse>(&mut recv).await? {
            Some(FileResponse::Done {
                bytes: _,
                crc32,
                saved_name,
            }) => {
                if crc32 != local_crc {
                    bail!("CRC32 校验不一致（本地={local_crc:08x}, 远端={crc32:08x}）");
                }
                Ok(TransferReceipt {
                    filename: saved_name.unwrap_or(filename),
                    saved_path: None,
                    bytes: total_size,
                    resumed_bytes: resume_offset,
                    crc32,
                    elapsed: start.elapsed(),
                    path,
                })
            }
            Some(FileResponse::Error { message }) => bail!("远端写入失败：{message}"),
            other => bail!("非预期完成响应：{other:?}"),
        };

    conn.close(0u32.into(), b"push done");
    result
}

pub(crate) async fn pull_file_impl(
    client: &IrohRemoteClient,
    target: &PeerTarget,
    remote_name: &str,
    dest: PullDestination,
    on_progress: Option<ProgressCallback>,
) -> Result<TransferReceipt> {
    let requested_offset = resolve_pull_destination(&dest, remote_name)
        .ok()
        .and_then(|p| {
            let part = PathBuf::from(format!("{}.meshdesk.part", p.display()));
            std::fs::symlink_metadata(&part)
                .ok()
                .filter(|m| m.is_file() && m.len() > 0)
                .map(|m| m.len())
        })
        .unwrap_or(0);

    // 仅对建连与握手阶段施加超时，避免大文件下载超过 20 秒被误杀
    let (conn, path, mut recv, confirmed_name, total_size, confirmed_offset) =
        with_optional_timeout(target.timeout, "下载文件握手超时", async {
            let conn = client.connect_file_service(target).await?;
            let path = inspect_active_path(&conn);
            let (mut send, mut recv) = conn.open_bi().await.context("打开文件通道失败")?;
            write_frame(
                &mut send,
                &FileRequest::Pull {
                    filename: remote_name.to_string(),
                    access_token: target.access_token.clone(),
                    offset: requested_offset,
                },
            )
            .await?;
            let _ = send.finish();
            let (confirmed_name, total_size, confirmed_offset) =
                match read_frame::<_, FileResponse>(&mut recv).await? {
                    Some(FileResponse::FileMeta {
                        filename,
                        size,
                        offset,
                    }) => (filename, size, offset),
                    Some(FileResponse::Error { message }) => bail!("远端拒绝下载：{message}"),
                    other => bail!("收到非预期响应：{other:?}"),
                };
            Ok((conn, path, recv, confirmed_name, total_size, confirmed_offset))
        })
        .await?;
        if confirmed_offset > total_size
            || (confirmed_offset > 0 && confirmed_offset != requested_offset)
        {
            bail!("远端返回不匹配的续传偏移：{confirmed_offset}（请求 {requested_offset}）");
        }

        let dest_path = resolve_pull_destination(&dest, &confirmed_name)?;
        if let Some(parent) = dest_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let part_path = PathBuf::from(format!("{}.meshdesk.part", dest_path.display()));

        let mut file = if confirmed_offset > 0 {
            tokio::fs::OpenOptions::new()
                .write(true)
                .append(true)
                .open(&part_path)
                .await
                .with_context(|| format!("无法打开续传临时文件 {}", part_path.display()))?
        } else {
            tokio::fs::File::create(&part_path)
                .await
                .with_context(|| format!("无法创建临时文件 {}", part_path.display()))?
        };

        let start = Instant::now();
        let mut last_report = Instant::now();
        let mut buf = vec![0u8; FILE_CHUNK_SIZE];
        let mut remaining = total_size.saturating_sub(confirmed_offset);
        let mut received = 0u64;
        let mut hasher = Crc32::new();

        if let Some(cb) = &on_progress {
            cb(TransferProgress {
                transferred_bytes: confirmed_offset,
                total_bytes: total_size,
                elapsed: Duration::ZERO,
            });
        }

        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            match recv.read(&mut buf[..to_read]).await {
                Ok(Some(n)) if n > 0 => {
                    if let Err(err) = file.write_all(&buf[..n]).await {
                        drop(file);
                        let _ = tokio::fs::remove_file(&part_path).await;
                        return Err(err).context("写入本地临时文件失败");
                    }
                    hasher.update(&buf[..n]);
                    received += n as u64;
                    remaining -= n as u64;

                    let delay = client.pacing_delay();
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }

                    if let Some(cb) = &on_progress
                        && last_report.elapsed() >= Duration::from_millis(150)
                    {
                        cb(TransferProgress {
                            transferred_bytes: confirmed_offset + received,
                            total_bytes: total_size,
                            elapsed: start.elapsed(),
                        });
                        last_report = Instant::now();
                    }
                }
                Ok(_) => {
                    let _ = file.flush().await;
                    drop(file);
                    if confirmed_offset + received == 0 {
                        let _ = tokio::fs::remove_file(&part_path).await;
                    }
                    bail!(
                        "传输中断：已接收 {}/{total_size} 字节（再次下载将自动断点续传）",
                        confirmed_offset + received
                    );
                }
                Err(err) => {
                    let _ = file.flush().await;
                    drop(file);
                    if confirmed_offset + received == 0 {
                        let _ = tokio::fs::remove_file(&part_path).await;
                    }
                    return Err(err).context("读取远端文件流失败");
                }
            }
        }

        file.flush().await?;
        drop(file);
        let local_crc = hasher.finalize();

        if let Some(cb) = &on_progress {
            cb(TransferProgress {
                transferred_bytes: confirmed_offset + received,
                total_bytes: total_size,
                elapsed: start.elapsed(),
            });
        }

        let result = match read_frame::<_, FileResponse>(&mut recv).await? {
            Some(FileResponse::Done {
                bytes: _,
                crc32,
                ..
            }) => {
                if crc32 != local_crc {
                    let _ = tokio::fs::remove_file(&part_path).await;
                    bail!("CRC32 校验不一致（本地={local_crc:08x}, 远端={crc32:08x}）");
                }
                replace_file_atomic(&part_path, &dest_path).await?;
                Ok(TransferReceipt {
                    filename: sanitize_relative_path(&confirmed_name)
                        .or_else(|_| {
                            sanitize_remote_filename(&confirmed_name).map_err(|e| e.to_string())
                        })
                        .unwrap_or(confirmed_name),
                    saved_path: Some(dest_path),
                    bytes: total_size,
                    resumed_bytes: confirmed_offset,
                    crc32,
                    elapsed: start.elapsed(),
                    path,
                })
            }
            Some(FileResponse::Error { message }) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                bail!("远端错误：{message}");
            }
            other => {
                let _ = tokio::fs::remove_file(&part_path).await;
                bail!("非预期完成响应：{other:?}");
            }
        };

    conn.close(0u32.into(), b"pull done");
    result
}

/// 强制清洗远端返回的文件名：剥离任何 POSIX/Windows 目录前缀，拒绝空名、`.`、`..` 或空字符。
fn sanitize_remote_filename(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        bail!("远端文件名无效");
    }
    let last_segment = trimmed.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if last_segment.is_empty() || last_segment == "." || last_segment == ".." {
        bail!("远端文件名包含非法路径片段：{raw:?}");
    }
    if last_segment.len() > 255 {
        bail!("远端文件名超过 255 字节上限");
    }
    Ok(last_segment.to_string())
}

pub(crate) fn resolve_pull_destination(
    dest: &PullDestination,
    confirmed_name: &str,
) -> Result<PathBuf> {
    match dest {
        PullDestination::IntoDir(dir) => {
            if let Ok(safe_rel) = sanitize_relative_path(confirmed_name) {
                let mut out = dir.clone();
                for seg in safe_rel.split('/') {
                    out.push(seg);
                }
                Ok(out)
            } else {
                let safe_name = sanitize_remote_filename(confirmed_name)?;
                Ok(dir.join(safe_name))
            }
        }
        PullDestination::ExactPath(path) => Ok(path.clone()),
    }
}
