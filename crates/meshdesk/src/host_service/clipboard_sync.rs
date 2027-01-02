//! 被控端剪贴板后台轮询与图片分块发送/接收辅助模块。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arboard::Clipboard;
use meshdesk_media::clipboard::{ClipboardPayload, ClipboardState};
use meshdesk_media::clipboard_image::{ClipboardImageReassembler, split_clipboard_image_chunks};
use meshdesk_proto::ControlMessage;
use tokio::sync::mpsc as tokio_mpsc;
use tracing::{debug, warn};

/// 启动被控端剪贴板轮询线程（支持纯文本与能力协商后的 PNG 图片分块推送）。
pub(super) fn spawn_host_clipboard_poller(
    stop: Arc<AtomicBool>,
    state: Arc<ClipboardState>,
    allow_image: bool,
    ctrl_tx: tokio_mpsc::Sender<ControlMessage>,
) {
    let _ = std::thread::Builder::new()
        .name("meshdesk-host-clipboard".to_string())
        .spawn(move || {
            let mut clipboard = match Clipboard::new() {
                Ok(c) => c,
                Err(err) => {
                    warn!(%err, "host clipboard unavailable");
                    return;
                }
            };
            let mut next_transfer_id: u32 = 1;
            while !stop.load(Ordering::Relaxed) {
                match state.poll_local_payload(&mut clipboard, allow_image) {
                    Some(ClipboardPayload::Text(text)) => {
                        let _ = ctrl_tx.try_send(ControlMessage::ClipboardText { text });
                    }
                    Some(ClipboardPayload::ImagePng(png)) => {
                        let tid = next_transfer_id;
                        next_transfer_id = next_transfer_id.wrapping_add(1).max(1);
                        if let Ok(chunks) = split_clipboard_image_chunks(tid, &png) {
                            for msg in chunks {
                                if ctrl_tx.blocking_send(msg).is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    None => {}
                }
                std::thread::sleep(Duration::from_millis(400));
            }
        });
}

/// 处理来自主控端的剪贴板 PNG 分块，完整校验后写入被控端系统剪贴板。
pub(super) fn handle_incoming_clipboard_image_chunk(
    reassembler: &mut ClipboardImageReassembler,
    state: &ClipboardState,
    transfer_id: u32,
    total_bytes: u32,
    offset: u32,
    sha256: [u8; 32],
    data: &[u8],
) {
    if let Some(png) = reassembler.push_chunk(transfer_id, total_bytes, offset, sha256, data)
        && let Err(err) = state.apply_remote_image_png(&png)
    {
        debug!(%err, "failed to apply remote clipboard PNG image");
    }
}
