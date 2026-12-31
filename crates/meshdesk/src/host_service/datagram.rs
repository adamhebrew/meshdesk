//! 被控端输入注入线程与 QUIC 不可靠数据报（Datagram）高频鼠标移动接收任务。
//!
//! 仅在 `StartStream` 鉴权通过并启用输入注入后启动：
//! - `MouseMove` 走 10 字节不可靠 Datagram，彻底消除与控制流按键/点击之间的队头阻塞；
//! - 点击、按键、滚轮等需要严格可靠投递的事件继续走控制双向流。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use iroh::endpoint::Connection;
use meshdesk_media::input::{InputInjector, MonitorBounds};
use meshdesk_proto::decode_mouse_move_datagram;
use tracing::{debug, warn};

use super::video_pipeline::InputCommand;

pub(super) fn spawn_datagram_input_loop(
    connection: Connection,
    input_tx: mpsc::SyncSender<InputCommand>,
    stop_flag: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while !stop_flag.load(Ordering::Relaxed) {
            let bytes = match connection.read_datagram().await {
                Ok(b) => b,
                Err(err) => {
                    debug!(%err, "datagram input reader stopped");
                    break;
                }
            };
            if let Some(ev) = decode_mouse_move_datagram(&bytes) {
                meshdesk_media::power::wake_display_throttled(5000);
                let _ = input_tx.try_send(InputCommand::Event(ev));
            }
        }
    })
}

pub(super) fn spawn_input_injector_thread(
    bounds: MonitorBounds,
    rx: mpsc::Receiver<InputCommand>,
) {
    std::thread::Builder::new()
        .name("meshdesk-input-injector".to_string())
        .spawn(move || {
            let mut injector = match InputInjector::new_with_bounds(bounds) {
                Ok(inj) => inj,
                Err(err) => {
                    warn!(
                        %err,
                        os = %std::env::consts::OS,
                        "input injector unavailable (macOS: enable Accessibility in System Settings -> Privacy & Security; Windows: run with matching elevation for UAC windows)"
                    );
                    return;
                }
            };
            // 仅在启动时与注入失败时按需附着活动桌面，避免每个鼠标事件触发 Win32 OpenInputDesktop/SetThreadDesktop。
            let _ = meshdesk_media::power::attach_thread_to_active_input_desktop();
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    InputCommand::Event(ev) => {
                        if let Err(err) = injector.apply(ev.clone()) {
                            if meshdesk_media::power::attach_thread_to_active_input_desktop() {
                                if let Err(retry_err) = injector.apply(ev) {
                                    debug!(%retry_err, "input event apply error after desktop re-attach");
                                }
                            } else {
                                debug!(%err, "input event apply error");
                            }
                        }
                    }
                    InputCommand::UpdateBounds(new_bounds) => {
                        injector.update_bounds(new_bounds);
                    }
                }
            }
        })
        .ok();
}
