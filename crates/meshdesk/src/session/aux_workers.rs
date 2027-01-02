//! 单会话辅助流协程：独立 QUIC 实时音频播放（`ALPN_AUDIO`）与本地剪贴板轮询同步。
//!
//! 与主视频/控制流解耦，确保音频或剪贴板初始化失败（如无音频设备/无桌面剪贴板）时
//! 绝不中断远控视频与键鼠操作。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arboard::Clipboard;
use iroh::{Endpoint, EndpointAddr};
use meshdesk_media::audio::{decode_ima_adpcm_mono, spawn_audio_playback_thread};
use meshdesk_media::clipboard::{ClipboardPayload, ClipboardState};
use meshdesk_media::clipboard_image::split_clipboard_image_chunks;
use meshdesk_proto::{
    ALPN_AUDIO, ALPN_AUDIO_LEGACY, AUDIO_CODEC_ADPCM_IMA, AUDIO_CODEC_PCM_I16, AudioStartRequest,
    AudioStartResponse, ControlMessage, read_audio_frame, read_frame, write_frame,
};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Semaphore, mpsc as tokio_mpsc};
use tracing::debug;

pub(super) struct AuxWorkersConfig {
    pub rt_handle: TokioHandle,
    pub endpoint: Endpoint,
    pub addr: EndpointAddr,
    pub access_token: Option<String>,
    pub stop_flag: Arc<AtomicBool>,
    pub video_paused: Arc<AtomicBool>,
    pub user_muted: Arc<AtomicBool>,
    pub clipboard_enabled: Arc<AtomicBool>,
    pub clipboard_image_enabled: Arc<AtomicBool>,
    pub view_only: bool,
    pub ctrl_tx: tokio_mpsc::Sender<ControlMessage>,
}

/// 一键启动单会话的实时音频接收播放协程与本地剪贴板轮询线程，返回 `(ClipboardState, auto_muted)`。
pub(super) fn spawn_session_aux_workers(
    cfg: AuxWorkersConfig,
) -> (Arc<ClipboardState>, Arc<AtomicBool>) {
    let clipboard_state = ClipboardState::shared();
    let auto_muted = Arc::new(AtomicBool::new(false));
    spawn_session_clipboard_poller(
        Arc::clone(&cfg.stop_flag),
        Arc::clone(&cfg.video_paused),
        Arc::clone(&cfg.clipboard_enabled),
        Arc::clone(&cfg.clipboard_image_enabled),
        cfg.view_only,
        Arc::clone(&clipboard_state),
        cfg.ctrl_tx,
    );
    spawn_session_audio_task(
        &cfg.rt_handle,
        AudioWorkerConfig {
            endpoint: cfg.endpoint,
            addr: cfg.addr,
            access_token: cfg.access_token,
            stop_flag: cfg.stop_flag,
            user_muted: cfg.user_muted,
            video_paused: cfg.video_paused,
            auto_muted: Arc::clone(&auto_muted),
        },
    );
    (clipboard_state, auto_muted)
}

struct AudioWorkerConfig {
    endpoint: Endpoint,
    addr: EndpointAddr,
    access_token: Option<String>,
    stop_flag: Arc<AtomicBool>,
    user_muted: Arc<AtomicBool>,
    video_paused: Arc<AtomicBool>,
    auto_muted: Arc<AtomicBool>,
}

/// 启动独立 QUIC 音频连接与本地低延迟播放线程；若被控端未开启音频则静默退出。
fn spawn_session_audio_task(rt: &TokioHandle, cfg: AudioWorkerConfig) {
    rt.spawn(async move {
        let conn = match cfg.endpoint.connect(cfg.addr.clone(), ALPN_AUDIO).await {
            Ok(c) => c,
            Err(_) => match cfg
                .endpoint
                .connect(cfg.addr.clone(), ALPN_AUDIO_LEGACY)
                .await
            {
                Ok(c) => c,
                Err(err) => {
                    debug!(%err, "session audio connect skipped");
                    return;
                }
            },
        };

        let Ok((mut send, mut recv)) = conn.open_bi().await else {
            return;
        };
        let req = AudioStartRequest {
            access_token: cfg.access_token.clone(),
        };
        if write_frame(&mut send, &req).await.is_err() {
            return;
        }
        let _ = send.finish();

        let Ok(Some(AudioStartResponse::Ready { .. })) =
            read_frame::<_, AudioStartResponse>(&mut recv).await
        else {
            return;
        };

        let effective_muted = Arc::new(AtomicBool::new(compute_effective_mute(
            &cfg.user_muted,
            &cfg.video_paused,
            &cfg.auto_muted,
        )));
        let ring = match spawn_audio_playback_thread(
            Arc::clone(&cfg.stop_flag),
            Arc::clone(&effective_muted),
        ) {
            Ok(r) => r,
            Err(err) => {
                debug!(%err, "local audio playback unavailable");
                conn.close(0u32.into(), b"no audio output");
                return;
            }
        };

        let sem = Arc::new(Semaphore::new(4));
        let mut mute_tick = tokio::time::interval(Duration::from_millis(100));
        mute_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        while !cfg.stop_flag.load(Ordering::Relaxed) {
            tokio::select! {
                _ = mute_tick.tick() => {
                    let muted = compute_effective_mute(
                        &cfg.user_muted,
                        &cfg.video_paused,
                        &cfg.auto_muted,
                    );
                    effective_muted.store(muted, Ordering::Relaxed);
                }
                uni_res = conn.accept_uni() => {
                    let Ok(mut uni) = uni_res else {
                        break;
                    };
                    let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
                        break;
                    };
                    let ring_c = Arc::clone(&ring);
                    let eff_c = Arc::clone(&effective_muted);
                    tokio::spawn(async move {
                        let _permit = permit;
                        let Ok((hdr, payload)) = read_audio_frame(&mut uni).await else {
                            return;
                        };
                        if eff_c.load(Ordering::Relaxed) || payload.is_empty() {
                            return;
                        }
                        let samples = decode_audio_payload(hdr.codec, &payload);
                        if !samples.is_empty() {
                            ring_c.push_mono(&samples, hdr.sample_rate);
                        }
                    });
                }
            }
        }
        conn.close(0u32.into(), b"audio closed");
    });
}

/// 启动本地剪贴板轮询线程：仅在前台活跃、允许操控且开启剪贴板同步时将本地文本或 PNG 图片推送给被控端。
pub(super) fn spawn_session_clipboard_poller(
    stop_flag: Arc<AtomicBool>,
    video_paused: Arc<AtomicBool>,
    clipboard_enabled: Arc<AtomicBool>,
    clipboard_image_enabled: Arc<AtomicBool>,
    view_only: bool,
    clipboard_state: Arc<ClipboardState>,
    ctrl_tx: tokio_mpsc::Sender<ControlMessage>,
) {
    if view_only {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("meshdesk-client-clipboard".to_string())
        .spawn(move || {
            let Ok(mut clipboard) = Clipboard::new() else {
                return;
            };
            let mut next_transfer_id: u32 = 1;
            while !stop_flag.load(Ordering::Relaxed) {
                if clipboard_enabled.load(Ordering::Relaxed) && !video_paused.load(Ordering::Relaxed) {
                    let allow_img = clipboard_image_enabled.load(Ordering::Relaxed);
                    match clipboard_state.poll_local_payload(&mut clipboard, allow_img) {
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
                }
                std::thread::sleep(Duration::from_millis(400));
            }
        });
}

fn compute_effective_mute(
    user_muted: &AtomicBool,
    video_paused: &AtomicBool,
    auto_muted: &AtomicBool,
) -> bool {
    user_muted.load(Ordering::Relaxed)
        || video_paused.load(Ordering::Relaxed)
        || auto_muted.load(Ordering::Relaxed)
}

fn decode_audio_payload(codec: u8, payload: &[u8]) -> Vec<i16> {
    match codec {
        AUDIO_CODEC_ADPCM_IMA => decode_ima_adpcm_mono(payload),
        AUDIO_CODEC_PCM_I16 => payload
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_mute_combines_user_background_and_auto_flags() {
        let u = AtomicBool::new(false);
        let p = AtomicBool::new(false);
        let a = AtomicBool::new(false);
        assert!(!compute_effective_mute(&u, &p, &a));
        p.store(true, Ordering::Relaxed);
        assert!(compute_effective_mute(&u, &p, &a));
        p.store(false, Ordering::Relaxed);
        a.store(true, Ordering::Relaxed);
        assert!(compute_effective_mute(&u, &p, &a));
    }

    #[test]
    fn decode_audio_payload_handles_pcm_and_unknown_codecs() {
        let pcm_bytes = [100i16.to_le_bytes(), (-200i16).to_le_bytes()].concat();
        assert_eq!(
            decode_audio_payload(AUDIO_CODEC_PCM_I16, &pcm_bytes),
            vec![100, -200]
        );
        assert!(decode_audio_payload(99, &pcm_bytes).is_empty());
    }
}
