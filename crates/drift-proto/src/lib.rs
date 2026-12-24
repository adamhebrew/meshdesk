use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 应用层协议标识（ALPN），在 QUIC TLS 握手阶段协商。
pub const ALPN: &[u8] = b"/drift/v1";

/// 单条控制消息最大长度（1 MiB），防止恶意/异常长度前缀导致 OOM。
const MAX_FRAME_LEN: usize = 1024 * 1024;

/// 控制流上的基础消息类型。
/// 第一步用于验证连通性、路径切换与 RTT；后续可扩展视频协商与键鼠输入。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    /// 连通性/延迟探测请求
    Ping {
        seq: u64,
        sent_at_us: u64,
        payload: String,
    },
    /// 连通性/延迟探测响应
    Pong {
        seq: u64,
        sent_at_us: u64,
        payload: String,
        host_note: String,
    },
}

/// 以 4 字节大端长度前缀写入一条 JSON 帧。
pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(msg).context("serialize control message")?;
    if payload.len() > MAX_FRAME_LEN {
        bail!("control frame too large: {} bytes", payload.len());
    }
    let len = payload.len() as u32;
    writer
        .write_all(&len.to_be_bytes())
        .await
        .context("write frame length")?;
    writer
        .write_all(&payload)
        .await
        .context("write frame payload")?;
    writer.flush().await.context("flush frame")?;
    Ok(())
}

/// 读取一条带 4 字节大端长度前缀的 JSON 帧。
/// 对端正常关闭流时返回 `Ok(None)`。
pub async fn read_frame<R, T>(reader: &mut R) -> Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("read frame length"),
    }

    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_LEN {
        bail!("incoming frame exceeds limit: {len} bytes");
    }

    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .context("read frame payload")?;

    let msg = serde_json::from_slice(&payload).context("deserialize control message")?;
    Ok(Some(msg))
}
