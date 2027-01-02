//! 独立版本化二进制控制协议 v2（`ALPN_V2 = "/sync-media/v2"`）。
//!
//! 帧信封固定 10 字节：`[magic: "MD"][version: u8][flags: u8][tag: u16 BE][len: u32 BE][payload]`：
//! - 热路径高频事件（`MouseMove` 8B、`MouseButton` 2B、`MouseWheel` 8B、`PhysicalKey` 3B、`StreamFeedback` 14B、
//!   `SetViewport` 10B、零负载指令 `RequestKeyframe`/`WakeHost`/`SendSas`/`ReleaseAll`/`RestoreHostDisplay`）走原生二进制编码；
//! - 低频复杂握手/元数据消息在 v2 信封内携带 JSON 负载，兼顾字段演进灵活性；
//! - 遇到未知 `tag` 时自动跳过 `payload_len` 字节并返回 `V2Frame::Unknown`，彻底杜绝前向升级导致旧端断连。

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{
    ChromaMode, ControlMessage, CursorShapeKind, InputEvent, KeyCode, MAX_CONTROL_FRAME_LEN,
    MouseButtonKind, read_frame, write_frame,
};

/// 独立版本化二进制控制协议 v2 ALPN。
pub const ALPN_V2: &[u8] = b"/sync-media/v2";

pub const PROTO_V2_MAGIC: [u8; 2] = *b"MD";
pub const PROTO_V2_VERSION: u8 = 2;
pub const V2_HEADER_LEN: usize = 10;

/// QUIC 不可靠数据报（Datagram）高频鼠标移动帧魔数与固定 10 字节长度：`["MM"][x: f32 BE][y: f32 BE]`。
pub const DATAGRAM_MOUSE_MOVE_MAGIC: [u8; 2] = *b"MM";
pub const DATAGRAM_MOUSE_MOVE_LEN: usize = 10;

/// 将归一化鼠标移动坐标零分配编码为 10 字节 QUIC Datagram 负载。
pub fn encode_mouse_move_datagram(x: f32, y: f32) -> [u8; DATAGRAM_MOUSE_MOVE_LEN] {
    let mut buf = [0u8; DATAGRAM_MOUSE_MOVE_LEN];
    buf[0..2].copy_from_slice(&DATAGRAM_MOUSE_MOVE_MAGIC);
    buf[2..6].copy_from_slice(&x.clamp(0.0, 1.0).to_be_bytes());
    buf[6..10].copy_from_slice(&y.clamp(0.0, 1.0).to_be_bytes());
    buf
}

/// 解析 10 字节 QUIC Datagram 鼠标移动帧；魔数、长度或浮点非法（NaN/Inf）时返回 `None`。
pub fn decode_mouse_move_datagram(bytes: &[u8]) -> Option<InputEvent> {
    if bytes.len() != DATAGRAM_MOUSE_MOVE_LEN || bytes[0..2] != DATAGRAM_MOUSE_MOVE_MAGIC {
        return None;
    }
    let x = f32::from_be_bytes(bytes[2..6].try_into().ok()?);
    let y = f32::from_be_bytes(bytes[6..10].try_into().ok()?);
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some(InputEvent::MouseMove {
        x: x.clamp(0.0, 1.0),
        y: y.clamp(0.0, 1.0),
    })
}

const V2_FLAG_BINARY: u8 = 0;
const V2_FLAG_JSON: u8 = 1 << 0;

const TAG_PING: u16 = 0x0001;
const TAG_PONG: u16 = 0x0002;
const TAG_MOUSE_MOVE: u16 = 0x0010;
const TAG_MOUSE_BUTTON: u16 = 0x0011;
const TAG_MOUSE_WHEEL: u16 = 0x0012;
const TAG_PHYSICAL_KEY: u16 = 0x0013;
const TAG_KEY: u16 = 0x0014;
const TAG_TEXT: u16 = 0x0015;
const TAG_RELEASE_ALL: u16 = 0x0016;
const TAG_STREAM_FEEDBACK: u16 = 0x0020;
const TAG_REQUEST_KEYFRAME: u16 = 0x0021;
const TAG_WAKE_HOST: u16 = 0x0022;
const TAG_SEND_SAS: u16 = 0x0023;
const TAG_SWITCH_MONITOR: u16 = 0x0024;
const TAG_RESTORE_HOST_DISPLAY: u16 = 0x0025;
const TAG_START_STREAM: u16 = 0x0030;
const TAG_STREAM_INFO: u16 = 0x0031;
const TAG_AUTH_FAILED: u16 = 0x0032;
const TAG_HOST_STATUS: u16 = 0x0033;
const TAG_CLIPBOARD_TEXT: u16 = 0x0034;
const TAG_SET_VIEWPORT: u16 = 0x0035;
const TAG_CHAT_TEXT: u16 = 0x0036;
const TAG_CURSOR_UPDATE: u16 = 0x0037;
const TAG_SET_CHROMA_MODE: u16 = 0x0038;
const TAG_CLIPBOARD_IMAGE_CHUNK: u16 = 0x0039;

/// 协商后的控制流线协议版本（支持 v2 二进制与 v1 JSON 双栈兼容）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlProtocol {
    V1Json,
    V2Binary,
}

/// v2 二进制控制帧解码结果。
#[derive(Debug, Clone)]
pub enum V2Frame {
    Control(ControlMessage),
    Unknown {
        version: u8,
        tag: u16,
        payload_len: usize,
    },
}

fn encode_v2_message(msg: &ControlMessage) -> Result<(u8, u16, Vec<u8>)> {
    match msg {
        ControlMessage::Input(InputEvent::MouseMove { x, y }) => {
            let mut buf = Vec::with_capacity(8);
            buf.extend_from_slice(&x.to_be_bytes());
            buf.extend_from_slice(&y.to_be_bytes());
            Ok((V2_FLAG_BINARY, TAG_MOUSE_MOVE, buf))
        }
        ControlMessage::Input(InputEvent::MouseButton { button, pressed }) => {
            let btn = match button {
                MouseButtonKind::Left => 0u8,
                MouseButtonKind::Right => 1u8,
                MouseButtonKind::Middle => 2u8,
            };
            Ok((V2_FLAG_BINARY, TAG_MOUSE_BUTTON, vec![btn, u8::from(*pressed)]))
        }
        ControlMessage::Input(InputEvent::MouseWheel { dx, dy }) => {
            let mut buf = Vec::with_capacity(8);
            buf.extend_from_slice(&dx.to_be_bytes());
            buf.extend_from_slice(&dy.to_be_bytes());
            Ok((V2_FLAG_BINARY, TAG_MOUSE_WHEEL, buf))
        }
        ControlMessage::Input(InputEvent::PhysicalKey {
            hid,
            pressed,
            fallback,
        }) => {
            let mut buf = Vec::with_capacity(16);
            buf.extend_from_slice(&hid.to_be_bytes());
            buf.push(u8::from(*pressed));
            if let Some(fb) = fallback {
                buf.push(1);
                buf.extend_from_slice(&serde_json::to_vec(fb).context("encode fallback key")?);
            } else {
                buf.push(0);
            }
            Ok((V2_FLAG_BINARY, TAG_PHYSICAL_KEY, buf))
        }
        ControlMessage::Input(InputEvent::Text { text }) => {
            Ok((V2_FLAG_BINARY, TAG_TEXT, text.as_bytes().to_vec()))
        }
        ControlMessage::Input(InputEvent::ReleaseAll) => {
            Ok((V2_FLAG_BINARY, TAG_RELEASE_ALL, Vec::new()))
        }
        ControlMessage::StreamFeedback {
            rtt_ms,
            decoded_fps,
            dropped_frames,
            direct,
        } => {
            let mut buf = Vec::with_capacity(14);
            buf.extend_from_slice(&rtt_ms.to_be_bytes());
            buf.push(*decoded_fps);
            buf.extend_from_slice(&dropped_frames.to_be_bytes());
            buf.push(u8::from(*direct));
            Ok((V2_FLAG_BINARY, TAG_STREAM_FEEDBACK, buf))
        }
        ControlMessage::RequestKeyframe => Ok((V2_FLAG_BINARY, TAG_REQUEST_KEYFRAME, Vec::new())),
        ControlMessage::WakeHost => Ok((V2_FLAG_BINARY, TAG_WAKE_HOST, Vec::new())),
        ControlMessage::SendSas => Ok((V2_FLAG_BINARY, TAG_SEND_SAS, Vec::new())),
        ControlMessage::SwitchMonitor { monitor_index } => Ok((V2_FLAG_BINARY, TAG_SWITCH_MONITOR, (*monitor_index as u32).to_be_bytes().to_vec())),
        ControlMessage::RestoreHostDisplay => Ok((V2_FLAG_BINARY, TAG_RESTORE_HOST_DISPLAY, Vec::new())),
        ControlMessage::ClipboardText { text } => Ok((V2_FLAG_BINARY, TAG_CLIPBOARD_TEXT, text.as_bytes().to_vec())),
        ControlMessage::ClipboardImageChunk { transfer_id, total_bytes, offset, sha256, data } => {
            let mut buf = Vec::with_capacity(44 + data.len());
            buf.extend_from_slice(&transfer_id.to_be_bytes()); buf.extend_from_slice(&total_bytes.to_be_bytes());
            buf.extend_from_slice(&offset.to_be_bytes()); buf.extend_from_slice(sha256); buf.extend_from_slice(data);
            Ok((V2_FLAG_BINARY, TAG_CLIPBOARD_IMAGE_CHUNK, buf))
        }
        ControlMessage::ChatText { text } => Ok((V2_FLAG_BINARY, TAG_CHAT_TEXT, text.as_bytes().to_vec())),
        ControlMessage::CursorUpdate { x_norm, y_norm, visible, shape } => {
            let mut buf = Vec::with_capacity(10);
            let (x, y) = (if x_norm.is_finite() { x_norm.clamp(0.0, 1.0) } else { 0.0 }, if y_norm.is_finite() { y_norm.clamp(0.0, 1.0) } else { 0.0 });
            buf.extend_from_slice(&x.to_be_bytes()); buf.extend_from_slice(&y.to_be_bytes());
            buf.push(u8::from(*visible)); buf.push(shape.to_wire_u8());
            Ok((V2_FLAG_BINARY, TAG_CURSOR_UPDATE, buf))
        }
        ControlMessage::SetChromaMode { mode } => Ok((V2_FLAG_BINARY, TAG_SET_CHROMA_MODE, vec![mode.to_wire_u8()])),
        ControlMessage::SetViewport {
            logical_width,
            logical_height,
            scale_factor_x100,
            encode_max_width,
            request_host_mode_match,
        } => {
            let mut buf = Vec::with_capacity(10);
            buf.extend_from_slice(&logical_width.to_be_bytes());
            buf.extend_from_slice(&logical_height.to_be_bytes());
            buf.extend_from_slice(&scale_factor_x100.to_be_bytes());
            buf.extend_from_slice(&encode_max_width.to_be_bytes());
            buf.push(u8::from(*request_host_mode_match));
            buf.push(0);
            Ok((V2_FLAG_BINARY, TAG_SET_VIEWPORT, buf))
        }
        other => {
            let tag = match other {
                ControlMessage::Ping { .. } => TAG_PING,
                ControlMessage::Pong { .. } => TAG_PONG,
                ControlMessage::Input(InputEvent::Key { .. }) => TAG_KEY,
                ControlMessage::StartStream { .. } => TAG_START_STREAM,
                ControlMessage::StreamInfo { .. } => TAG_STREAM_INFO,
                ControlMessage::AuthFailed { .. } => TAG_AUTH_FAILED,
                ControlMessage::HostStatus { .. } => TAG_HOST_STATUS,
                _ => 0xFFFF,
            };
            let json = serde_json::to_vec(other).context("serialize v2 json payload")?;
            Ok((V2_FLAG_JSON, tag, json))
        }
    }
}

fn decode_v2_payload(version: u8, flags: u8, tag: u16, payload: &[u8]) -> Result<V2Frame> {
    if (flags & V2_FLAG_JSON) != 0 {
        return match serde_json::from_slice::<ControlMessage>(payload) {
            Ok(msg) => Ok(V2Frame::Control(msg)),
            Err(_) => Ok(V2Frame::Unknown {
                version,
                tag,
                payload_len: payload.len(),
            }),
        };
    }

    let msg = match tag {
        TAG_MOUSE_MOVE if payload.len() >= 8 => ControlMessage::Input(InputEvent::MouseMove {
            x: f32::from_be_bytes(payload[0..4].try_into().unwrap()),
            y: f32::from_be_bytes(payload[4..8].try_into().unwrap()),
        }),
        TAG_MOUSE_BUTTON if payload.len() >= 2 => {
            let button = match payload[0] {
                0 => MouseButtonKind::Left,
                1 => MouseButtonKind::Right,
                _ => MouseButtonKind::Middle,
            };
            ControlMessage::Input(InputEvent::MouseButton {
                button,
                pressed: payload[1] != 0,
            })
        }
        TAG_MOUSE_WHEEL if payload.len() >= 8 => ControlMessage::Input(InputEvent::MouseWheel {
            dx: i32::from_be_bytes(payload[0..4].try_into().unwrap()),
            dy: i32::from_be_bytes(payload[4..8].try_into().unwrap()),
        }),
        TAG_PHYSICAL_KEY if payload.len() >= 4 => {
            let hid = u16::from_be_bytes(payload[0..2].try_into().unwrap());
            let pressed = payload[2] != 0;
            let fallback = if payload[3] != 0 && payload.len() > 4 {
                serde_json::from_slice::<KeyCode>(&payload[4..]).ok()
            } else {
                None
            };
            ControlMessage::Input(InputEvent::PhysicalKey {
                hid,
                pressed,
                fallback,
            })
        }
        TAG_TEXT => ControlMessage::Input(InputEvent::Text {
            text: String::from_utf8(payload.to_vec()).context("invalid utf-8 in v2 text")?,
        }),
        TAG_RELEASE_ALL => ControlMessage::Input(InputEvent::ReleaseAll),
        TAG_STREAM_FEEDBACK if payload.len() >= 14 => ControlMessage::StreamFeedback {
            rtt_ms: f32::from_be_bytes(payload[0..4].try_into().unwrap()),
            decoded_fps: payload[4],
            dropped_frames: u64::from_be_bytes(payload[5..13].try_into().unwrap()),
            direct: payload[13] != 0,
        },
        TAG_REQUEST_KEYFRAME => ControlMessage::RequestKeyframe,
        TAG_WAKE_HOST => ControlMessage::WakeHost,
        TAG_SEND_SAS => ControlMessage::SendSas,
        TAG_SWITCH_MONITOR if payload.len() >= 4 => ControlMessage::SwitchMonitor {
            monitor_index: u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize,
        },
        TAG_RESTORE_HOST_DISPLAY => ControlMessage::RestoreHostDisplay,
        TAG_CLIPBOARD_TEXT => ControlMessage::ClipboardText {
            text: String::from_utf8(payload.to_vec()).context("invalid utf-8 in v2 clipboard")?,
        },
        TAG_CLIPBOARD_IMAGE_CHUNK if payload.len() >= 44 => {
            let mut sha256 = [0u8; 32]; sha256.copy_from_slice(&payload[12..44]);
            ControlMessage::ClipboardImageChunk {
                transfer_id: u32::from_be_bytes(payload[0..4].try_into().unwrap()), total_bytes: u32::from_be_bytes(payload[4..8].try_into().unwrap()),
                offset: u32::from_be_bytes(payload[8..12].try_into().unwrap()), sha256, data: payload[44..].to_vec(),
            }
        },
        TAG_CHAT_TEXT => ControlMessage::ChatText {
            text: String::from_utf8(payload.to_vec()).context("invalid utf-8 in v2 chat")?,
        },
        TAG_CURSOR_UPDATE if payload.len() >= 10 => {
            let (rx, ry) = (f32::from_be_bytes(payload[0..4].try_into().unwrap()), f32::from_be_bytes(payload[4..8].try_into().unwrap()));
            ControlMessage::CursorUpdate {
                x_norm: if rx.is_finite() { rx.clamp(0.0, 1.0) } else { 0.0 }, y_norm: if ry.is_finite() { ry.clamp(0.0, 1.0) } else { 0.0 },
                visible: payload[8] != 0, shape: CursorShapeKind::from_wire_u8(payload[9]),
            }
        }
        TAG_SET_CHROMA_MODE if !payload.is_empty() => ControlMessage::SetChromaMode { mode: ChromaMode::from_wire_u8(payload[0]) },
        TAG_SET_VIEWPORT if payload.len() >= 9 => ControlMessage::SetViewport {
            logical_width: u16::from_be_bytes(payload[0..2].try_into().unwrap()),
            logical_height: u16::from_be_bytes(payload[2..4].try_into().unwrap()),
            scale_factor_x100: u16::from_be_bytes(payload[4..6].try_into().unwrap()),
            encode_max_width: u16::from_be_bytes(payload[6..8].try_into().unwrap()),
            request_host_mode_match: payload[8] != 0,
        },
        _ => {
            return Ok(V2Frame::Unknown {
                version,
                tag,
                payload_len: payload.len(),
            });
        }
    };
    Ok(V2Frame::Control(msg))
}

/// 写入一条版本化二进制 v2 控制帧。
pub async fn write_frame_v2<W: AsyncWrite + Unpin>(writer: &mut W, msg: &ControlMessage) -> Result<()> {
    let (flags, tag, payload) = encode_v2_message(msg)?;
    if payload.len() > MAX_CONTROL_FRAME_LEN { bail!("v2 control frame too large: {} bytes", payload.len()); }
    let mut hdr = [0u8; V2_HEADER_LEN];
    hdr[0..2].copy_from_slice(&PROTO_V2_MAGIC);
    hdr[2] = PROTO_V2_VERSION; hdr[3] = flags;
    hdr[4..6].copy_from_slice(&tag.to_be_bytes());
    hdr[6..10].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    writer.write_all(&hdr).await.context("write v2 control header")?;
    if !payload.is_empty() { writer.write_all(&payload).await.context("write v2 control payload")?; }
    writer.flush().await.context("flush v2 control frame")?;
    Ok(())
}

/// 读取一条版本化二进制 v2 控制帧（对端正常关闭返回 `Ok(None)`，未知变体返回 `V2Frame::Unknown`）。
pub async fn read_frame_v2<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<V2Frame>> {
    let mut hdr = [0u8; V2_HEADER_LEN];
    match reader.read_exact(&mut hdr).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("read v2 control header"),
    }
    if hdr[0..2] != PROTO_V2_MAGIC { bail!("invalid v2 control magic: {:02x?}", &hdr[0..2]); }
    let (version, flags) = (hdr[2], hdr[3]);
    let tag = u16::from_be_bytes(hdr[4..6].try_into().unwrap());
    let len = u32::from_be_bytes(hdr[6..10].try_into().unwrap()) as usize;
    if len > MAX_CONTROL_FRAME_LEN { bail!("incoming v2 control frame exceeds limit: {len} bytes"); }
    let mut payload = vec![0u8; len];
    if len > 0 { reader.read_exact(&mut payload).await.context("read v2 control payload")?; }
    decode_v2_payload(version, flags, tag, &payload).map(Some)
}

/// 按协商后的协议版本（v1 JSON / v2 二进制）统一写入控制消息。
pub async fn write_control_frame<W>(
    proto: ControlProtocol,
    writer: &mut W,
    msg: &ControlMessage,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    match proto {
        ControlProtocol::V1Json => write_frame(writer, msg).await,
        ControlProtocol::V2Binary => write_frame_v2(writer, msg).await,
    }
}

/// 按协商后的协议版本（v1 JSON / v2 二进制）统一读取控制消息；v2 未知扩展消息自动静默跳过不中断会话。
pub async fn read_control_frame<R>(
    proto: ControlProtocol,
    reader: &mut R,
) -> Result<Option<ControlMessage>>
where
    R: AsyncRead + Unpin,
{
    match proto {
        ControlProtocol::V1Json => read_frame(reader).await,
        ControlProtocol::V2Binary => loop {
            match read_frame_v2(reader).await? {
                Some(V2Frame::Control(msg)) => return Ok(Some(msg)),
                Some(V2Frame::Unknown { .. }) => continue,
                None => return Ok(None),
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn v2_binary_roundtrip_and_compact_hot_path_sizes() {
        let mut wire = Vec::new();
        let move_ev = ControlMessage::Input(InputEvent::MouseMove { x: 0.25, y: 0.75 });
        write_frame_v2(&mut wire, &move_ev).await.unwrap();
        // 10B 信封头 + 8B 坐标负载 = 18B（远小于 JSON 的 ~45B）
        assert_eq!(wire.len(), 18);

        let sas = ControlMessage::SendSas;
        write_frame_v2(&mut wire, &sas).await.unwrap();
        // 零负载指令仅占 10B
        assert_eq!(wire.len(), 28);

        let fb = ControlMessage::StreamFeedback {
            rtt_ms: 18.5,
            decoded_fps: 60,
            dropped_frames: 3,
            direct: true,
        };
        write_frame_v2(&mut wire, &fb).await.unwrap();

        let mut cursor = wire.as_slice();
        match read_frame_v2(&mut cursor).await.unwrap().unwrap() {
            V2Frame::Control(ControlMessage::Input(InputEvent::MouseMove { x, y })) => {
                assert!((x - 0.25).abs() < 1e-6 && (y - 0.75).abs() < 1e-6);
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(matches!(
            read_frame_v2(&mut cursor).await.unwrap(),
            Some(V2Frame::Control(ControlMessage::SendSas))
        ));
        match read_frame_v2(&mut cursor).await.unwrap().unwrap() {
            V2Frame::Control(ControlMessage::StreamFeedback {
                rtt_ms,
                decoded_fps,
                dropped_frames,
                direct,
            }) => {
                assert!((rtt_ms - 18.5).abs() < 1e-4);
                assert_eq!(decoded_fps, 60);
                assert_eq!(dropped_frames, 3);
                assert!(direct);
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert!(read_frame_v2(&mut cursor).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn v2_skips_unknown_future_tag_without_breaking_stream() {
        let mut wire = Vec::new();
        // 注入一条未来版本的新增未知消息 tag=0x0999，负载 5 字节
        wire.extend_from_slice(&PROTO_V2_MAGIC);
        wire.push(3); // future minor/major version
        wire.push(V2_FLAG_BINARY);
        wire.extend_from_slice(&0x0999u16.to_be_bytes());
        wire.extend_from_slice(&5u32.to_be_bytes());
        wire.extend_from_slice(b"hello");
        // 紧接着发送合法已知消息
        write_frame_v2(&mut wire, &ControlMessage::WakeHost)
            .await
            .unwrap();

        let mut cursor = wire.as_slice();
        let next = read_control_frame(ControlProtocol::V2Binary, &mut cursor)
            .await
            .unwrap();
        assert!(matches!(next, Some(ControlMessage::WakeHost)));
    }

    #[tokio::test]
    async fn v2_chat_text_roundtrip() {
        let mut wire = Vec::new();
        let msg = ControlMessage::ChatText {
            text: "远控会话测试消息".to_string(),
        };
        write_frame_v2(&mut wire, &msg).await.unwrap();
        let mut cursor = wire.as_slice();
        match read_control_frame(ControlProtocol::V2Binary, &mut cursor)
            .await
            .unwrap()
        {
            Some(ControlMessage::ChatText { text }) => assert_eq!(text, "远控会话测试消息"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn v2_cursor_update_binary_roundtrip_is_20_bytes() {
        let mut wire = Vec::new();
        let msg = ControlMessage::CursorUpdate {
            x_norm: 0.42,
            y_norm: 0.78,
            visible: true,
            shape: CursorShapeKind::Text,
        };
        write_frame_v2(&mut wire, &msg).await.unwrap();
        // 10B 信封头 + 10B 负载 = 20B
        assert_eq!(wire.len(), 20);
        let mut cursor = wire.as_slice();
        match read_control_frame(ControlProtocol::V2Binary, &mut cursor)
            .await
            .unwrap()
        {
            Some(ControlMessage::CursorUpdate {
                x_norm,
                y_norm,
                visible,
                shape,
            }) => {
                assert!((x_norm - 0.42).abs() < 1e-6);
                assert!((y_norm - 0.78).abs() < 1e-6);
                assert!(visible);
                assert_eq!(shape, CursorShapeKind::Text);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn v2_set_chroma_mode_binary_roundtrip_is_11_bytes() {
        let mut wire = Vec::new();
        write_frame_v2(&mut wire, &ControlMessage::SetChromaMode { mode: ChromaMode::Always444 }).await.unwrap();
        assert_eq!(wire.len(), 11);
        let mut cursor = wire.as_slice();
        match read_control_frame(ControlProtocol::V2Binary, &mut cursor).await.unwrap() {
            Some(ControlMessage::SetChromaMode { mode }) => assert_eq!(mode, ChromaMode::Always444),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn v2_clipboard_image_chunk_binary_roundtrip() {
        let mut wire = Vec::new();
        let sha = [0x5Au8; 32];
        let payload = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
        let msg = ControlMessage::ClipboardImageChunk { transfer_id: 9, total_bytes: 8, offset: 0, sha256: sha, data: payload.clone() };
        write_frame_v2(&mut wire, &msg).await.unwrap();
        assert_eq!(wire.len(), 10 + 44 + payload.len());
        let mut cursor = wire.as_slice();
        match read_control_frame(ControlProtocol::V2Binary, &mut cursor).await.unwrap() {
            Some(ControlMessage::ClipboardImageChunk { transfer_id, total_bytes, offset, sha256, data }) => {
                assert_eq!((transfer_id, total_bytes, offset), (9, 8, 0));
                assert_eq!(sha256, sha); assert_eq!(data, payload);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn mouse_move_datagram_roundtrip_and_rejects_malformed_input() {
        let encoded = encode_mouse_move_datagram(0.375, 0.8125);
        assert_eq!(encoded.len(), DATAGRAM_MOUSE_MOVE_LEN);
        match decode_mouse_move_datagram(&encoded) {
            Some(InputEvent::MouseMove { x, y }) => {
                assert!((x - 0.375).abs() < 1e-6 && (y - 0.8125).abs() < 1e-6);
            }
            other => panic!("unexpected datagram decode: {other:?}"),
        }

        assert!(decode_mouse_move_datagram(b"MM1234").is_none());
        assert!(decode_mouse_move_datagram(b"XX00000000").is_none());
        let mut nan_pkt = encoded;
        nan_pkt[2..6].copy_from_slice(&f32::NAN.to_be_bytes());
        assert!(decode_mouse_move_datagram(&nan_pkt).is_none());
    }
}
