use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use iroh::{
    Endpoint, EndpointAddr,
    endpoint::{Connection, RecvStream, SendStream},
};
use meshdesk_proto::{
    ALPN, ALPN_FILE, ControlMessage, Crc32, FILE_CHUNK_SIZE, FileRequest, FileResponse, read_frame,
    write_frame,
};
use meshdesk_transport::path::{PathSnapshot, inspect_active_path};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
    pub crc32: u32,
    pub elapsed: Duration,
    pub path: PathSnapshot,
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

/// 基于 `iroh::Endpoint` 的生产环境 [`RemoteClient`] adapter。
#[derive(Debug, Clone)]
pub struct IrohRemoteClient {
    endpoint: Endpoint,
}

impl IrohRemoteClient {
    pub fn new(endpoint: Endpoint) -> Self {
        Self { endpoint }
    }
}

struct IrohProbeSession {
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    initial_path: PathSnapshot,
    timeout: Option<Duration>,
    next_seq: u64,
}

impl ProbeSession for IrohProbeSession {
    fn initial_path(&self) -> PathSnapshot {
        self.initial_path.clone()
    }

    fn ping<'a>(&'a mut self, payload: &'a str) -> BoxFuture<'a, Result<ProbeSample>> {
        Box::pin(async move {
            let seq = self.next_seq;
            self.next_seq += 1;
            let timeout = self.timeout;
            let payload_owned = payload.to_string();

            with_optional_timeout(timeout, "探测超时", async {
                let t0 = Instant::now();
                write_frame(
                    &mut self.send,
                    &ControlMessage::Ping {
                        seq,
                        sent_at_us: now_us(),
                        payload: payload_owned,
                    },
                )
                .await?;

                match read_frame::<_, ControlMessage>(&mut self.recv).await? {
                    Some(ControlMessage::Pong {
                        seq: rseq,
                        payload,
                        host_note,
                        ..
                    }) => Ok(ProbeSample {
                        seq: rseq,
                        payload,
                        rtt: t0.elapsed(),
                        path: inspect_active_path(&self.conn),
                        host_note,
                    }),
                    Some(ControlMessage::AuthFailed { reason }) => bail!("远端拒绝：{reason}"),
                    Some(other) => bail!("收到非预期探测响应：{other:?}"),
                    None => bail!("远端已关闭探测通道"),
                }
            })
            .await
        })
    }

    fn close(mut self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let _ = self.send.finish();
            self.conn.close(0u32.into(), b"probe done");
        })
    }
}

impl RemoteClient for IrohRemoteClient {
    fn list_files<'a>(&'a self, target: &'a PeerTarget) -> BoxFuture<'a, Result<RemoteDirListing>> {
        Box::pin(async move {
            with_optional_timeout(target.timeout, "读取远端文件列表超时", async {
                let conn = self
                    .endpoint
                    .connect(target.addr.clone(), ALPN_FILE)
                    .await
                    .context("连接远端文件服务失败")?;
                let path = inspect_active_path(&conn);
                let (mut send, mut recv) = conn.open_bi().await.context("打开文件通道失败")?;

                write_frame(
                    &mut send,
                    &FileRequest::List {
                        access_token: target.access_token.clone(),
                    },
                )
                .await?;
                let _ = send.finish();

                let resp = read_frame::<_, FileResponse>(&mut recv).await?;
                conn.close(0u32.into(), b"list done");

                match resp {
                    Some(FileResponse::ListResult { dir, files }) => Ok(RemoteDirListing {
                        dir,
                        files: files
                            .into_iter()
                            .map(|f| RemoteFileItem {
                                name: f.name,
                                size: f.size,
                            })
                            .collect(),
                        path,
                    }),
                    Some(FileResponse::Error { message }) => bail!("远端拒绝：{message}"),
                    other => bail!("收到非预期响应：{other:?}"),
                }
            })
            .await
        })
    }

    fn push_file<'a>(
        &'a self,
        target: &'a PeerTarget,
        local_path: &'a Path,
        remote_name: Option<&'a str>,
        on_progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, Result<TransferReceipt>> {
        Box::pin(async move {
            with_optional_timeout(target.timeout, "上传文件超时", async {
                let mut file = tokio::fs::File::open(local_path)
                    .await
                    .with_context(|| format!("无法打开本地文件 {}", local_path.display()))?;
                let meta = file.metadata().await?;
                if !meta.is_file() {
                    bail!("{} 不是常规文件", local_path.display());
                }
                let total_size = meta.len();
                let filename = match remote_name {
                    Some(name) if !name.trim().is_empty() => name.trim().to_string(),
                    _ => local_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|n| !n.is_empty())
                        .context("无效的本地文件名")?
                        .to_string(),
                };

                let conn = self
                    .endpoint
                    .connect(target.addr.clone(), ALPN_FILE)
                    .await
                    .context("连接远端文件服务失败")?;
                let path = inspect_active_path(&conn);
                let (mut send, mut recv) = conn.open_bi().await.context("打开文件通道失败")?;

                write_frame(
                    &mut send,
                    &FileRequest::Push {
                        filename: filename.clone(),
                        size: total_size,
                        access_token: target.access_token.clone(),
                    },
                )
                .await?;

                match read_frame::<_, FileResponse>(&mut recv).await? {
                    Some(FileResponse::Ready) => {}
                    Some(FileResponse::Error { message }) => bail!("远端拒绝上传：{message}"),
                    other => bail!("收到非预期响应：{other:?}"),
                }

                let start = Instant::now();
                let mut last_report = Instant::now();
                let mut buf = vec![0u8; FILE_CHUNK_SIZE];
                let mut sent = 0u64;
                let mut hasher = Crc32::new();

                if let Some(cb) = &on_progress {
                    cb(TransferProgress {
                        transferred_bytes: 0,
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

                    if let Some(cb) = &on_progress
                        && last_report.elapsed() >= Duration::from_millis(150)
                    {
                        cb(TransferProgress {
                            transferred_bytes: sent,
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
                        transferred_bytes: sent,
                        total_bytes: total_size,
                        elapsed: start.elapsed(),
                    });
                }

                let result = match read_frame::<_, FileResponse>(&mut recv).await? {
                    Some(FileResponse::Done {
                        bytes,
                        crc32,
                        saved_name,
                    }) => {
                        if crc32 != local_crc {
                            bail!("CRC32 校验不一致（本地={local_crc:08x}, 远端={crc32:08x}）");
                        }
                        Ok(TransferReceipt {
                            filename: saved_name.unwrap_or(filename),
                            saved_path: None,
                            bytes,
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
            })
            .await
        })
    }

    fn pull_file<'a>(
        &'a self,
        target: &'a PeerTarget,
        remote_name: &'a str,
        dest: PullDestination,
        on_progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, Result<TransferReceipt>> {
        Box::pin(async move {
            with_optional_timeout(target.timeout, "下载文件超时", async {
                let conn = self
                    .endpoint
                    .connect(target.addr.clone(), ALPN_FILE)
                    .await
                    .context("连接远端文件服务失败")?;
                let path = inspect_active_path(&conn);
                let (mut send, mut recv) = conn.open_bi().await.context("打开文件通道失败")?;

                write_frame(
                    &mut send,
                    &FileRequest::Pull {
                        filename: remote_name.to_string(),
                        access_token: target.access_token.clone(),
                    },
                )
                .await?;
                let _ = send.finish();

                let (confirmed_name, total_size) =
                    match read_frame::<_, FileResponse>(&mut recv).await? {
                        Some(FileResponse::FileMeta { filename, size }) => (filename, size),
                        Some(FileResponse::Error { message }) => bail!("远端拒绝下载：{message}"),
                        other => bail!("收到非预期响应：{other:?}"),
                    };

                let dest_path = resolve_pull_destination(&dest, &confirmed_name)?;
                if let Some(parent) = dest_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                let part_path = PathBuf::from(format!("{}.meshdesk.part", dest_path.display()));

                let mut file = tokio::fs::File::create(&part_path)
                    .await
                    .with_context(|| format!("无法创建临时文件 {}", part_path.display()))?;

                let start = Instant::now();
                let mut last_report = Instant::now();
                let mut buf = vec![0u8; FILE_CHUNK_SIZE];
                let mut remaining = total_size;
                let mut received = 0u64;
                let mut hasher = Crc32::new();

                if let Some(cb) = &on_progress {
                    cb(TransferProgress {
                        transferred_bytes: 0,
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

                            if let Some(cb) = &on_progress
                                && last_report.elapsed() >= Duration::from_millis(150)
                            {
                                cb(TransferProgress {
                                    transferred_bytes: received,
                                    total_bytes: total_size,
                                    elapsed: start.elapsed(),
                                });
                                last_report = Instant::now();
                            }
                        }
                        Ok(_) => {
                            drop(file);
                            let _ = tokio::fs::remove_file(&part_path).await;
                            bail!("传输中断：已接收 {received}/{total_size} 字节");
                        }
                        Err(err) => {
                            drop(file);
                            let _ = tokio::fs::remove_file(&part_path).await;
                            return Err(err).context("读取远端文件流失败");
                        }
                    }
                }

                file.flush().await?;
                drop(file);
                let local_crc = hasher.finalize();

                if let Some(cb) = &on_progress {
                    cb(TransferProgress {
                        transferred_bytes: received,
                        total_bytes: total_size,
                        elapsed: start.elapsed(),
                    });
                }

                let result = match read_frame::<_, FileResponse>(&mut recv).await? {
                    Some(FileResponse::Done { bytes, crc32, .. }) => {
                        if crc32 != local_crc {
                            let _ = tokio::fs::remove_file(&part_path).await;
                            bail!("CRC32 校验不一致（本地={local_crc:08x}, 远端={crc32:08x}）");
                        }
                        tokio::fs::rename(&part_path, &dest_path).await?;
                        Ok(TransferReceipt {
                            filename: sanitize_remote_filename(&confirmed_name)
                                .unwrap_or(confirmed_name),
                            saved_path: Some(dest_path),
                            bytes,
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
            })
            .await
        })
    }

    fn open_probe<'a>(
        &'a self,
        target: &'a PeerTarget,
    ) -> BoxFuture<'a, Result<Box<dyn ProbeSession>>> {
        Box::pin(async move {
            with_optional_timeout(target.timeout, "连接远端探测通道超时", async {
                let conn = self
                    .endpoint
                    .connect(target.addr.clone(), ALPN)
                    .await
                    .context("连接远端节点失败")?;
                let initial_path = inspect_active_path(&conn);
                let (send, recv) = conn.open_bi().await.context("打开控制流失败")?;
                let session: Box<dyn ProbeSession> = Box::new(IrohProbeSession {
                    conn,
                    send,
                    recv,
                    initial_path,
                    timeout: target.timeout,
                    next_seq: 1,
                });
                Ok(session)
            })
            .await
        })
    }
}

/// 强制清洗远端返回的文件名：剥离任何 POSIX/Windows 目录前缀，拒绝空名、`.`、`..` 或空字符。
fn sanitize_remote_filename(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        bail!("远端文件名无效");
    }
    let last_segment = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    if last_segment.is_empty() || last_segment == "." || last_segment == ".." {
        bail!("远端文件名包含非法路径片段：{raw:?}");
    }
    if last_segment.len() > 255 {
        bail!("远端文件名超过 255 字节上限");
    }
    Ok(last_segment.to_string())
}

fn resolve_pull_destination(dest: &PullDestination, confirmed_name: &str) -> Result<PathBuf> {
    match dest {
        PullDestination::IntoDir(dir) => {
            let safe_name = sanitize_remote_filename(confirmed_name)?;
            Ok(dir.join(safe_name))
        }
        PullDestination::ExactPath(path) => Ok(path.clone()),
    }
}

async fn with_optional_timeout<F, T>(
    timeout: Option<Duration>,
    label: &str,
    fut: F,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    match timeout {
        Some(dur) => match tokio::time::timeout(dur, fut).await {
            Ok(res) => res,
            Err(_) => bail!("{label}（{} 秒内未完成）", dur.as_secs()),
        },
        None => fut.await,
    }
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::RwLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use iroh::{RelayMode, endpoint::presets, protocol::Router};

    use crate::host_service::{HostRuntimeConfig, spawn_host_router};

    struct LoopbackHarness {
        host_addr: EndpointAddr,
        router: Router,
        client_ep: Endpoint,
        client: IrohRemoteClient,
        temp_root: PathBuf,
        host_dir: PathBuf,
    }

    impl LoopbackHarness {
        async fn start(access_token: Option<&str>) -> Result<Self> {
            let unique = format!(
                "meshdesk-test-{}-{}",
                std::process::id(),
                now_us()
            );
            let temp_root = std::env::temp_dir().join(unique);
            let host_dir = temp_root.join("host-shared");
            tokio::fs::create_dir_all(&host_dir).await?;

            let host_ep = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .alpns(vec![ALPN.to_vec(), ALPN_FILE.to_vec()])
                .bind()
                .await?;
            let host_addr = host_ep.addr();

            let host_cfg = HostRuntimeConfig {
                allow_peers: Arc::new(HashSet::new()),
                access_token: access_token.map(|s| Arc::new(s.to_string())),
                transfer_dir: Arc::new(host_dir.clone()),
                enable_file_transfer: true,
                max_upload_file_mb: 64,
                max_transfer_dir_mb: 128,
                allow_input: false,
                enable_clipboard: false,
                enable_audio: false,
                default_monitor: 0,
                default_bitrate_kbps: 2000,
            };

            let router = spawn_host_router(host_ep, Arc::new(RwLock::new(host_cfg)));

            let client_ep = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await?;
            let client = IrohRemoteClient::new(client_ep.clone());

            Ok(Self {
                host_addr,
                router,
                client_ep,
                client,
                temp_root,
                host_dir,
            })
        }

        async fn shutdown(self) {
            self.client_ep.close().await;
            let _ = self.router.shutdown().await;
            let _ = tokio::fs::remove_dir_all(&self.temp_root).await;
        }
    }

    #[test]
    fn sanitize_remote_filename_blocks_path_traversal() {
        let dir = PathBuf::from("/tmp/meshdesk-safe");
        let resolved =
            resolve_pull_destination(&PullDestination::IntoDir(dir.clone()), "../../etc/passwd")
                .expect("should strip traversal prefix");
        assert_eq!(resolved, dir.join("passwd"));

        let win_resolved = resolve_pull_destination(
            &PullDestination::IntoDir(dir.clone()),
            r"..\..\Windows\System32\calc.exe",
        )
        .expect("should strip windows traversal prefix");
        assert_eq!(win_resolved, dir.join("calc.exe"));

        assert!(resolve_pull_destination(&PullDestination::IntoDir(dir.clone()), "..").is_err());
        assert!(resolve_pull_destination(&PullDestination::IntoDir(dir.clone()), "   ").is_err());

        let exact = PathBuf::from("/custom/out/file.bin");
        assert_eq!(
            resolve_pull_destination(&PullDestination::ExactPath(exact.clone()), "../../ignored")
                .unwrap(),
            exact
        );
    }

    #[tokio::test]
    async fn timeout_enforced_when_operation_exceeds_limit() {
        let err = with_optional_timeout(Some(Duration::from_millis(20)), "测试超时", async {
            tokio::time::sleep(Duration::from_millis(120)).await;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .expect_err("should time out");
        assert!(err.to_string().contains("测试超时"));
    }

    #[tokio::test]
    async fn loopback_push_list_pull_roundtrip_with_crc32_and_progress() -> Result<()> {
        let h = LoopbackHarness::start(Some("secret-pass-42")).await?;
        let target = PeerTarget {
            addr: h.host_addr.clone(),
            access_token: Some("secret-pass-42".to_string()),
            timeout: Some(Duration::from_secs(10)),
        };

        // 192 KiB payload (3x FILE_CHUNK_SIZE) to exercise multi-chunk streaming and CRC32
        let payload: Vec<u8> = (0..(FILE_CHUNK_SIZE * 3 + 123))
            .map(|i| ((i * 31 + 7) % 251) as u8)
            .collect();
        let src_file = h.temp_root.join("sample.bin");
        tokio::fs::write(&src_file, &payload).await?;

        let push_ticks = Arc::new(AtomicUsize::new(0));
        let push_ticks_cb = Arc::clone(&push_ticks);
        let push_receipt = h
            .client
            .push_file(
                &target,
                &src_file,
                Some("uploaded.bin"),
                Some(Arc::new(move |_| {
                    push_ticks_cb.fetch_add(1, Ordering::Relaxed);
                })),
            )
            .await?;

        assert_eq!(push_receipt.filename, "uploaded.bin");
        assert_eq!(push_receipt.bytes, payload.len() as u64);
        assert!(push_ticks.load(Ordering::Relaxed) >= 2);
        assert!(h.host_dir.join("uploaded.bin").exists());
        assert!(!h.host_dir.join("uploaded.bin.meshdesk.part").exists());

        let listing = h.client.list_files(&target).await?;
        assert_eq!(listing.files.len(), 1);
        assert_eq!(listing.files[0].name, "uploaded.bin");
        assert_eq!(listing.files[0].size, payload.len() as u64);

        let dl_dir = h.temp_root.join("downloads");
        let pull_ticks = Arc::new(AtomicUsize::new(0));
        let pull_ticks_cb = Arc::clone(&pull_ticks);
        let pull_receipt = h
            .client
            .pull_file(
                &target,
                "uploaded.bin",
                PullDestination::IntoDir(dl_dir.clone()),
                Some(Arc::new(move |_| {
                    pull_ticks_cb.fetch_add(1, Ordering::Relaxed);
                })),
            )
            .await?;

        assert_eq!(pull_receipt.bytes, payload.len() as u64);
        assert_eq!(pull_receipt.crc32, push_receipt.crc32);
        assert!(pull_ticks.load(Ordering::Relaxed) >= 2);
        let saved = pull_receipt.saved_path.expect("saved_path should be set");
        assert_eq!(saved, dl_dir.join("uploaded.bin"));
        assert!(!dl_dir.join("uploaded.bin.meshdesk.part").exists());
        assert_eq!(tokio::fs::read(&saved).await?, payload);

        h.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn loopback_rejects_wrong_access_token() -> Result<()> {
        let h = LoopbackHarness::start(Some("right-token")).await?;
        let bad_target = PeerTarget {
            addr: h.host_addr.clone(),
            access_token: Some("wrong-token".to_string()),
            timeout: Some(Duration::from_secs(5)),
        };

        let err = h
            .client
            .list_files(&bad_target)
            .await
            .expect_err("wrong token must fail");
        assert!(err.to_string().contains("invalid or missing access token"));

        h.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn loopback_probe_session_and_ping_once() -> Result<()> {
        let h = LoopbackHarness::start(None).await?;
        let target = PeerTarget {
            addr: h.host_addr.clone(),
            access_token: None,
            timeout: Some(Duration::from_secs(5)),
        };

        let mut session = h.client.open_probe(&target).await?;
        let s1 = session.ping("hello-1").await?;
        let s2 = session.ping("hello-2").await?;
        assert_eq!(s1.seq, 1);
        assert_eq!(s1.payload, "hello-1");
        assert!(!s1.host_note.is_empty());
        assert_eq!(s2.seq, 2);
        assert_eq!(s2.payload, "hello-2");
        session.close().await;

        let single = h.client.ping_once(&target, "oneshot").await?;
        assert_eq!(single.seq, 1);
        assert_eq!(single.payload, "oneshot");

        h.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn loopback_allowlist_denial_surfaces_structured_reason() -> Result<()> {
        let unique = format!("meshdesk-allowlist-{}-{}", std::process::id(), now_us());
        let temp_root = std::env::temp_dir().join(unique);
        let host_dir = temp_root.join("host-shared");
        tokio::fs::create_dir_all(&host_dir).await?;

        let host_ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await?;
        let host_addr = host_ep.addr();
        let only_allowed = iroh::SecretKey::from_bytes(&[9u8; 32]).public();
        let host_cfg = HostRuntimeConfig {
            allow_peers: Arc::new(HashSet::from([only_allowed])),
            access_token: None,
            transfer_dir: Arc::new(host_dir),
            enable_file_transfer: false,
            max_upload_file_mb: 64,
            max_transfer_dir_mb: 128,
            allow_input: false,
            enable_clipboard: false,
            enable_audio: false,
            default_monitor: 0,
            default_bitrate_kbps: 2000,
        };
        let router = spawn_host_router(host_ep, Arc::new(RwLock::new(host_cfg)));

        let client_ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await?;
        let client = IrohRemoteClient::new(client_ep.clone());
        let target = PeerTarget {
            addr: host_addr,
            access_token: None,
            timeout: Some(Duration::from_secs(5)),
        };

        let err = client
            .ping_once(&target, "allowlist-check")
            .await
            .expect_err("unlisted peer must be rejected");
        assert!(
            err.to_string().contains("peer not in allowlist"),
            "unexpected error: {err}"
        );

        client_ep.close().await;
        let _ = router.shutdown().await;
        let _ = tokio::fs::remove_dir_all(&temp_root).await;
        Ok(())
    }
}
