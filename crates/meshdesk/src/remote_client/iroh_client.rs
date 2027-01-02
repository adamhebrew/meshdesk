use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use iroh::{
    Endpoint,
    endpoint::{Connection, RecvStream, SendStream},
};
use meshdesk_proto::{
    ALPN, ALPN_FILE, ALPN_FILE_LEGACY, ALPN_V2, ControlMessage, ControlProtocol, FileRequest,
    FileResponse, read_control_frame, read_frame, write_control_frame, write_frame,
};
use meshdesk_transport::path::{PathSnapshot, inspect_active_path};

use super::file_transfer::{pull_file_impl, push_file_impl};
use super::{
    BoxFuture, PeerTarget, ProbeSample, ProbeSession, ProgressCallback, PullDestination,
    RemoteClient, RemoteDirListing, RemoteFileItem, TransferReceipt, compute_pacing_delay,
};

/// 基于 `iroh::Endpoint` 的生产环境 [`RemoteClient`] adapter。
#[derive(Debug, Clone)]
pub struct IrohRemoteClient {
    pub(crate) endpoint: Endpoint,
    video_rtt_ms: Option<Arc<AtomicU32>>,
}

impl IrohRemoteClient {
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            video_rtt_ms: None,
        }
    }

    /// 绑定活跃远控视频会话的实时 RTT 原子读数，用于在大文件传输时自适应让出交互带宽。
    pub fn with_video_rtt(endpoint: Endpoint, video_rtt_ms: Arc<AtomicU32>) -> Self {
        Self {
            endpoint,
            video_rtt_ms: Some(video_rtt_ms),
        }
    }

    pub(crate) fn pacing_delay(&self) -> Duration {
        self.video_rtt_ms
            .as_ref()
            .map(|rtt| compute_pacing_delay(rtt.load(Ordering::Relaxed)))
            .unwrap_or(Duration::ZERO)
    }

    /// 连接远端文件传输服务（优先 `ALPN_FILE`，自动回退兼容旧版 `ALPN_FILE_LEGACY`）。
    pub(crate) async fn connect_file_service(&self, target: &PeerTarget) -> Result<Connection> {
        match self.endpoint.connect(target.addr.clone(), ALPN_FILE).await {
            Ok(conn) => Ok(conn),
            Err(primary_err) => self
                .endpoint
                .connect(target.addr.clone(), ALPN_FILE_LEGACY)
                .await
                .with_context(|| format!("连接远端文件服务失败（ALPN_FILE: {primary_err}）")),
        }
    }
}

struct IrohProbeSession {
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    protocol: ControlProtocol,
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
                write_control_frame(
                    self.protocol,
                    &mut self.send,
                    &ControlMessage::Ping {
                        seq,
                        sent_at_us: now_us(),
                        payload: payload_owned,
                    },
                )
                .await?;

                match read_control_frame(self.protocol, &mut self.recv).await? {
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
                let conn = self.connect_file_service(target).await?;
                let path = inspect_active_path(&conn);
                let (mut send, mut recv) = conn.open_bi().await.context("打开文件通道失败")?;

                write_frame(
                    &mut send,
                    &FileRequest::List {
                        access_token: target.access_token.clone(),
                        recursive: true,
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
        Box::pin(push_file_impl(self, target, local_path, remote_name, on_progress))
    }

    fn pull_file<'a>(
        &'a self,
        target: &'a PeerTarget,
        remote_name: &'a str,
        dest: PullDestination,
        on_progress: Option<ProgressCallback>,
    ) -> BoxFuture<'a, Result<TransferReceipt>> {
        Box::pin(pull_file_impl(self, target, remote_name, dest, on_progress))
    }

    fn open_probe<'a>(
        &'a self,
        target: &'a PeerTarget,
    ) -> BoxFuture<'a, Result<Box<dyn ProbeSession>>> {
        Box::pin(async move {
            with_optional_timeout(target.timeout, "连接远端探测通道超时", async {
                let (conn, protocol) = match self
                    .endpoint
                    .connect(target.addr.clone(), ALPN_V2)
                    .await
                {
                    Ok(c) => (c, ControlProtocol::V2Binary),
                    Err(_) => (
                        self.endpoint
                            .connect(target.addr.clone(), ALPN)
                            .await
                            .context("连接远端节点失败")?,
                        ControlProtocol::V1Json,
                    ),
                };
                let initial_path = inspect_active_path(&conn);
                let (send, recv) = conn.open_bi().await.context("打开控制流失败")?;
                let session: Box<dyn ProbeSession> = Box::new(IrohProbeSession {
                    conn,
                    send,
                    recv,
                    protocol,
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

pub(crate) async fn with_optional_timeout<F, T>(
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

pub(crate) fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}
