use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use clap::Parser;
use drift_media::{
    codec::{DecodedDisplayFrame, H264Decoder},
    freshness::FreshnessSlot,
};
use drift_proto::{
    ALPN, ControlMessage, InputEvent, KeyCode, MouseButtonKind, VideoFrameHeader, read_frame,
    read_video_frame, write_frame,
};
use drift_transport::{
    TransportConfig, bind_endpoint,
    path::{ActivePathKind, inspect_active_path},
    resolve_target_addr,
};
use iroh::RelayUrl;
use minifb::{Key, MouseButton, MouseMode, ScaleMode, Window, WindowOptions};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// 主控端程序（Windows / macOS Apple Silicon）
/// 默认进入实时远控桌面窗口；加 `--ping-only` 或 `--interactive` 可进行 Phase 1 网络与打洞诊断。
#[derive(Debug, Parser)]
#[command(name = "drift-client", version)]
struct Args {
    /// 被控端启动时打印的完整 Ticket（与 --peer-id 二选一）
    #[arg(long, conflicts_with = "peer_id")]
    ticket: Option<String>,

    /// 被控端的 EndpointId（配合 --relay-url 使用，无需每次复制 Ticket）
    #[arg(long, env = "DRIFT_PEER_ID", conflicts_with = "ticket")]
    peer_id: Option<String>,

    /// 自建 iroh-relay URL（与被控端保持一致）
    #[arg(long, env = "DRIFT_RELAY_URL")]
    relay_url: Option<RelayUrl>,

    /// 客户端持久化私钥路径（固定 EndpointId，便于写入 relay 与 host 白名单）
    #[arg(long, env = "DRIFT_CLIENT_KEY", default_value = "client.key")]
    key_path: PathBuf,

    /// 即使指定了自定义 relay，也同时开启 n0 公共发现服务
    #[arg(long, default_value_t = false)]
    enable_n0_discovery: bool,

    /// 远控画面最大编码宽度（默认 1280，传 0 使用被控端原生分辨率）
    #[arg(long, default_value_t = 1280)]
    max_width: u16,

    /// 目标帧率（1..=60）
    #[arg(long, default_value_t = 30)]
    fps: u8,

    /// 仅观看模式（不向被控端发送键鼠事件）
    #[arg(long, default_value_t = false)]
    view_only: bool,

    /// 仅执行 Phase 1 连通性与打洞延迟探测（不打开画面窗口）
    #[arg(long, default_value_t = false)]
    ping_only: bool,

    /// Ping 探测次数（0 表示持续运行；仅在 --ping-only 模式下生效）
    #[arg(long, default_value_t = 10)]
    count: u64,

    /// Ping 间隔（毫秒；仅在 --ping-only 模式下生效）
    #[arg(long, default_value_t = 1000)]
    interval_ms: u64,

    /// 进入 Phase 1 交互式文本 Echo 模式（不打开画面窗口）
    #[arg(long, default_value_t = false)]
    interactive: bool,
}

struct RawEncodedVideo {
    header: VideoFrameHeader,
    payload: Bytes,
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "drift_client=info,drift_transport=info,drift_media=info".into()),
        )
        .init();

    let args = Args::parse();

    if args.ping_only || args.interactive {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        return rt.block_on(run_diagnostic_mode(args));
    }

    // macOS 要求 GUI 窗口事件循环必须在主线程执行，因此将 Tokio 网络运行时放在后台线程
    run_remote_desktop_gui(args)
}

fn run_remote_desktop_gui(args: Args) -> Result<()> {
    let display_slot = FreshnessSlot::<DecodedDisplayFrame>::shared();
    let encoded_slot = FreshnessSlot::<RawEncodedVideo>::shared();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let status_text = Arc::new(Mutex::new("Connecting...".to_string()));
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlMessage>(256);

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(u16, u16)>>(1);

    // 1) 独立解码线程（从有界新鲜度槽位取最新 H.264 帧解码，避免阻塞 QUIC IO）
    let dec_stop = Arc::clone(&stop_flag);
    let dec_in = Arc::clone(&encoded_slot);
    let dec_out = Arc::clone(&display_slot);
    let dec_ctrl = ctrl_tx.clone();
    std::thread::Builder::new()
        .name("drift-h264-decoder".to_string())
        .spawn(move || {
            let mut decoder = match H264Decoder::new() {
                Ok(d) => d,
                Err(err) => {
                    warn!(%err, "failed to initialize H.264 decoder");
                    return;
                }
            };
            while !dec_stop.load(Ordering::Relaxed) {
                let Some(pkt) = dec_in.wait_take_timeout(Duration::from_millis(50)) else {
                    continue;
                };
                match decoder.decode_to_display(pkt.header.frame_id, pkt.header.pts_us, &pkt.payload)
                {
                    Ok(Some(frame)) => {
                        dec_out.push(frame);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        debug!(%err, "H.264 decode error; requesting keyframe");
                        let _ = dec_ctrl.try_send(ControlMessage::RequestKeyframe);
                    }
                }
            }
        })
        .context("failed to spawn decoder thread")?;

    // 2) 后台 Tokio 网络线程（iroh 建连 + 控制流 + 每帧 QUIC 单向视频流接收）
    let net_stop = Arc::clone(&stop_flag);
    let net_encoded = Arc::clone(&encoded_slot);
    let net_status = Arc::clone(&status_text);
    let view_only = args.view_only;
    let max_width = args.max_width;
    let target_fps = args.fps.clamp(1, 60);

    std::thread::Builder::new()
        .name("drift-net-runtime".to_string())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.into()));
                    return;
                }
            };

            rt.block_on(async move {
                let cfg = TransportConfig {
                    key_path: Some(args.key_path.clone()),
                    relay_url: args.relay_url.clone(),
                    enable_n0_discovery: args.enable_n0_discovery,
                    alpns: vec![],
                };

                let endpoint = match bind_endpoint(&cfg).await {
                    Ok(ep) => ep,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                endpoint.online().await;
                let my_id = endpoint.id();
                info!(%my_id, "drift-client online");

                let target = match resolve_target_addr(
                    args.ticket.as_deref(),
                    args.peer_id.as_deref(),
                    args.relay_url.as_ref(),
                ) {
                    Ok(t) => t,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                let conn = match endpoint.connect(target, ALPN).await {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.into()));
                        return;
                    }
                };

                let initial_path = inspect_active_path(&conn);
                info!(path = %initial_path, "connected to drift-host");

                let (mut ctrl_send, mut ctrl_recv) = match conn.open_bi().await {
                    Ok(bi) => bi,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.into()));
                        return;
                    }
                };

                if let Err(err) = write_frame(
                    &mut ctrl_send,
                    &ControlMessage::StartStream {
                        max_width,
                        fps: target_fps,
                    },
                )
                .await
                {
                    let _ = ready_tx.send(Err(err));
                    return;
                }

                let (init_w, init_h) = match read_frame::<_, ControlMessage>(&mut ctrl_recv).await {
                    Ok(Some(ControlMessage::StreamInfo {
                        width,
                        height,
                        fps,
                        codec,
                        screen_width,
                        screen_height,
                    })) => {
                        info!(
                            width,
                            height,
                            fps,
                            %codec,
                            screen_width,
                            screen_height,
                            "remote stream negotiated"
                        );
                        (width, height)
                    }
                    Ok(other) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!(
                            "unexpected handshake reply from host: {other:?}"
                        )));
                        return;
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                let _ = ready_tx.send(Ok((init_w, init_h)));

                // 路径监控任务：实时更新窗口标题中的 DIRECT / RELAY 与 RTT
                let path_conn = conn.clone();
                let path_stop = Arc::clone(&net_stop);
                let path_status = Arc::clone(&net_status);
                tokio::spawn(async move {
                    let mut last_kind = initial_path.kind;
                    while !path_stop.load(Ordering::Relaxed) {
                        let snap = inspect_active_path(&path_conn);
                        if snap.kind != last_kind {
                            if snap.kind == ActivePathKind::Direct {
                                info!(path = %snap, ">>> HOLE PUNCH UPGRADE: DIRECT P2P active");
                            } else {
                                info!(from = %last_kind, to = %snap.kind, "transport path changed");
                            }
                            last_kind = snap.kind;
                        }
                        if let Ok(mut s) = path_status.lock() {
                            let rtt_str = snap
                                .rtt
                                .map(|d| format!("{:.1}ms", d.as_secs_f64() * 1000.0))
                                .unwrap_or_else(|| "-".to_string());
                            *s = format!("{} | rtt={rtt_str}", snap.kind);
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                });

                // 视频流接收任务：并发接收每帧独立 QUIC 单向流，自动丢弃乱序旧帧
                let rx_conn = conn.clone();
                let rx_stop = Arc::clone(&net_stop);
                let latest_frame_id = Arc::new(AtomicU64::new(0));
                tokio::spawn(async move {
                    while !rx_stop.load(Ordering::Relaxed) {
                        let Ok(mut uni) = rx_conn.accept_uni().await else {
                            break;
                        };
                        let slot_ref = Arc::clone(&net_encoded);
                        let latest_ref = Arc::clone(&latest_frame_id);
                        tokio::spawn(async move {
                            match read_video_frame(&mut uni).await {
                                Ok((header, payload)) => {
                                    let prev = latest_ref.fetch_max(header.frame_id, Ordering::Relaxed);
                                    if header.frame_id > prev {
                                        slot_ref.push(RawEncodedVideo { header, payload });
                                    }
                                }
                                Err(err) => {
                                    debug!(%err, "failed to read incoming video frame");
                                }
                            }
                        });
                    }
                    rx_stop.store(true, Ordering::Relaxed);
                });

                // 控制流发送循环（转发键鼠事件与关键帧请求）
                while !net_stop.load(Ordering::Relaxed) {
                    tokio::select! {
                        maybe_msg = ctrl_rx.recv() => {
                            let Some(msg) = maybe_msg else {
                                break;
                            };
                            if let Err(err) = write_frame(&mut ctrl_send, &msg).await {
                                warn!(%err, "control stream write failed");
                                break;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                    }
                }

                let _ = ctrl_send.finish();
                conn.close(0u32.into(), b"client closed");
                endpoint.close().await;
            });
        })
        .context("failed to spawn network runtime thread")?;

    // 等待建连与流协商完成
    let (init_w, init_h) = ready_rx
        .recv()
        .context("network thread exited before stream handshake")??;

    let mut width = (init_w as usize).max(320);
    let mut height = (init_h as usize).max(240);
    let mut framebuffer = vec![0u32; width * height];

    let mut window = Window::new(
        "drift - connecting...",
        width,
        height,
        WindowOptions {
            resize: true,
            scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        },
    )
    .context("failed to create native client window")?;
    window.set_target_fps(60);

    let mut last_mouse: Option<(f32, f32)> = None;
    let mut last_buttons = [false; 3];
    let mut last_keys: HashSet<Key> = HashSet::new();

    let mut fps_frames = 0u32;
    let mut fps_timer = Instant::now();
    let mut current_fps = 0u32;

    while window.is_open() && !stop_flag.load(Ordering::Relaxed) {
        // Right Ctrl + Esc 退出客户端（保留普通 Esc 发给远端主机）
        if window.is_key_down(Key::RightCtrl) && window.is_key_down(Key::Escape) {
            break;
        }

        if let Some(frame) = display_slot.try_take() {
            width = frame.width;
            height = frame.height;
            framebuffer = frame.xrgb;
            fps_frames += 1;
        }

        if fps_timer.elapsed() >= Duration::from_secs(1) {
            current_fps = fps_frames;
            fps_frames = 0;
            fps_timer = Instant::now();

            let net_info = status_text
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default();
            let dropped = encoded_slot.dropped_count() + display_slot.dropped_count();
            window.set_title(&format!(
                "drift ({}x{}) | {net_info} | fps={current_fps} | drop={dropped} | RCtrl+Esc exit",
                width, height
            ));
        }

        window
            .update_with_buffer(&framebuffer, width, height)
            .context("failed to present framebuffer")?;

        if !view_only {
            forward_window_inputs(
                &window,
                width,
                height,
                &mut last_mouse,
                &mut last_buttons,
                &mut last_keys,
                &ctrl_tx,
            );
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
    Ok(())
}

fn forward_window_inputs(
    window: &Window,
    buf_w: usize,
    buf_h: usize,
    last_mouse: &mut Option<(f32, f32)>,
    last_buttons: &mut [bool; 3],
    last_keys: &mut HashSet<Key>,
    ctrl_tx: &mpsc::Sender<ControlMessage>,
) {
    if let Some((mx, my)) = window.get_mouse_pos(MouseMode::Clamp) {
        let nx = (mx / (buf_w.max(1) as f32)).clamp(0.0, 1.0);
        let ny = (my / (buf_h.max(1) as f32)).clamp(0.0, 1.0);
        let moved = match *last_mouse {
            Some((px, py)) => (nx - px).abs() > 0.0005 || (ny - py).abs() > 0.0005,
            None => true,
        };
        if moved {
            *last_mouse = Some((nx, ny));
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::MouseMove {
                x: nx,
                y: ny,
            }));
        }
    }

    let buttons = [
        (MouseButton::Left, MouseButtonKind::Left),
        (MouseButton::Right, MouseButtonKind::Right),
        (MouseButton::Middle, MouseButtonKind::Middle),
    ];
    for (idx, (mb, kind)) in buttons.iter().enumerate() {
        let down = window.get_mouse_down(*mb);
        if down != last_buttons[idx] {
            last_buttons[idx] = down;
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::MouseButton {
                button: *kind,
                pressed: down,
            }));
        }
    }

    if let Some((sx, sy)) = window.get_scroll_wheel() {
        let dx = sx.round() as i32;
        let dy = sy.round() as i32;
        if dx != 0 || dy != 0 {
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::MouseWheel { dx, dy }));
        }
    }

    let current_keys: HashSet<Key> = window.get_keys().into_iter().collect();
    for key in current_keys.difference(last_keys) {
        if let Some(code) = map_minifb_key(*key) {
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::Key {
                key: code,
                pressed: true,
            }));
        }
    }
    for key in last_keys.difference(&current_keys) {
        if let Some(code) = map_minifb_key(*key) {
            let _ = ctrl_tx.try_send(ControlMessage::Input(InputEvent::Key {
                key: code,
                pressed: false,
            }));
        }
    }
    *last_keys = current_keys;
}

fn map_minifb_key(key: Key) -> Option<KeyCode> {
    Some(match key {
        Key::A => KeyCode::Char('a'),
        Key::B => KeyCode::Char('b'),
        Key::C => KeyCode::Char('c'),
        Key::D => KeyCode::Char('d'),
        Key::E => KeyCode::Char('e'),
        Key::F => KeyCode::Char('f'),
        Key::G => KeyCode::Char('g'),
        Key::H => KeyCode::Char('h'),
        Key::I => KeyCode::Char('i'),
        Key::J => KeyCode::Char('j'),
        Key::K => KeyCode::Char('k'),
        Key::L => KeyCode::Char('l'),
        Key::M => KeyCode::Char('m'),
        Key::N => KeyCode::Char('n'),
        Key::O => KeyCode::Char('o'),
        Key::P => KeyCode::Char('p'),
        Key::Q => KeyCode::Char('q'),
        Key::R => KeyCode::Char('r'),
        Key::S => KeyCode::Char('s'),
        Key::T => KeyCode::Char('t'),
        Key::U => KeyCode::Char('u'),
        Key::V => KeyCode::Char('v'),
        Key::W => KeyCode::Char('w'),
        Key::X => KeyCode::Char('x'),
        Key::Y => KeyCode::Char('y'),
        Key::Z => KeyCode::Char('z'),
        Key::Key0 => KeyCode::Char('0'),
        Key::Key1 => KeyCode::Char('1'),
        Key::Key2 => KeyCode::Char('2'),
        Key::Key3 => KeyCode::Char('3'),
        Key::Key4 => KeyCode::Char('4'),
        Key::Key5 => KeyCode::Char('5'),
        Key::Key6 => KeyCode::Char('6'),
        Key::Key7 => KeyCode::Char('7'),
        Key::Key8 => KeyCode::Char('8'),
        Key::Key9 => KeyCode::Char('9'),
        Key::Minus => KeyCode::Char('-'),
        Key::Equal => KeyCode::Char('='),
        Key::LeftBracket => KeyCode::Char('['),
        Key::RightBracket => KeyCode::Char(']'),
        Key::Backslash => KeyCode::Char('\\'),
        Key::Semicolon => KeyCode::Char(';'),
        Key::Apostrophe => KeyCode::Char('\''),
        Key::Comma => KeyCode::Char(','),
        Key::Period => KeyCode::Char('.'),
        Key::Slash => KeyCode::Char('/'),
        Key::Backquote => KeyCode::Char('`'),
        Key::Enter => KeyCode::Enter,
        Key::Tab => KeyCode::Tab,
        Key::Backspace => KeyCode::Backspace,
        Key::Escape => KeyCode::Escape,
        Key::Space => KeyCode::Space,
        Key::Left => KeyCode::Left,
        Key::Right => KeyCode::Right,
        Key::Up => KeyCode::Up,
        Key::Down => KeyCode::Down,
        Key::Home => KeyCode::Home,
        Key::End => KeyCode::End,
        Key::PageUp => KeyCode::PageUp,
        Key::PageDown => KeyCode::PageDown,
        Key::Delete => KeyCode::Delete,
        Key::LeftShift | Key::RightShift => KeyCode::Shift,
        Key::LeftCtrl | Key::RightCtrl => KeyCode::Control,
        Key::LeftAlt | Key::RightAlt => KeyCode::Alt,
        Key::LeftSuper | Key::RightSuper => KeyCode::Meta,
        Key::F1 => KeyCode::F(1),
        Key::F2 => KeyCode::F(2),
        Key::F3 => KeyCode::F(3),
        Key::F4 => KeyCode::F(4),
        Key::F5 => KeyCode::F(5),
        Key::F6 => KeyCode::F(6),
        Key::F7 => KeyCode::F(7),
        Key::F8 => KeyCode::F(8),
        Key::F9 => KeyCode::F(9),
        Key::F10 => KeyCode::F(10),
        Key::F11 => KeyCode::F(11),
        Key::F12 => KeyCode::F(12),
        _ => return None,
    })
}

/// Phase 1 保留的网络连通性与打洞诊断模式（`--ping-only` / `--interactive`）。
async fn run_diagnostic_mode(args: Args) -> Result<()> {
    let cfg = TransportConfig {
        key_path: Some(args.key_path.clone()),
        relay_url: args.relay_url.clone(),
        enable_n0_discovery: args.enable_n0_discovery,
        alpns: vec![],
    };

    let endpoint = bind_endpoint(&cfg).await?;
    endpoint.online().await;

    let my_id = endpoint.id();
    info!(%my_id, "drift-client online (diagnostic mode)");

    let target = resolve_target_addr(
        args.ticket.as_deref(),
        args.peer_id.as_deref(),
        args.relay_url.as_ref(),
    )?;

    let connect_start = Instant::now();
    let conn = endpoint
        .connect(target, ALPN)
        .await
        .context("failed to connect to drift-host")?;

    let initial_path = inspect_active_path(&conn);
    println!(
        "Connected in {:.1}ms | client={}/{} | client_id={my_id} | path={initial_path}",
        connect_start.elapsed().as_secs_f64() * 1000.0,
        std::env::consts::OS,
        std::env::consts::ARCH,
    );

    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .context("failed to open control bi-stream")?;
    let mut last_kind = initial_path.kind;

    if args.interactive {
        println!("Interactive echo mode. Type a line and press Enter (Ctrl+D to quit):");
        let stdin = BufReader::new(tokio::io::stdin());
        let mut lines = stdin.lines();
        let mut seq = 1u64;

        while let Some(line) = lines.next_line().await? {
            let t0 = Instant::now();
            write_frame(
                &mut send,
                &ControlMessage::Ping {
                    seq,
                    sent_at_us: now_us(),
                    payload: line,
                },
            )
            .await?;

            match read_frame::<_, ControlMessage>(&mut recv).await? {
                Some(ControlMessage::Pong {
                    seq: rseq,
                    payload,
                    host_note,
                    ..
                }) => {
                    let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let path = inspect_active_path(&conn);
                    if path.kind != last_kind {
                        println!(">>> PATH SWITCHED: {last_kind} -> {} ({path})", path.kind);
                        last_kind = path.kind;
                    }
                    println!(
                        "[#{rseq}] echo={payload:?} | app_rtt={rtt_ms:.2}ms | client_path={path} | {host_note}"
                    );
                }
                Some(other) => bail!("unexpected response: {other:?}"),
                None => break,
            }
            seq += 1;
        }
    } else {
        let interval = Duration::from_millis(args.interval_ms);
        let mut seq = 1u64;

        loop {
            let t0 = Instant::now();
            write_frame(
                &mut send,
                &ControlMessage::Ping {
                    seq,
                    sent_at_us: now_us(),
                    payload: format!("ping-{seq}"),
                },
            )
            .await?;

            match read_frame::<_, ControlMessage>(&mut recv).await? {
                Some(ControlMessage::Pong {
                    seq: rseq,
                    host_note,
                    ..
                }) => {
                    let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let path = inspect_active_path(&conn);
                    if path.kind != last_kind {
                        if path.kind == ActivePathKind::Direct {
                            println!(">>> HOLE PUNCH UPGRADE: {last_kind} -> DIRECT ({path})");
                        } else {
                            println!(">>> PATH SWITCHED: {last_kind} -> {} ({path})", path.kind);
                        }
                        last_kind = path.kind;
                    }
                    println!(
                        "[#{rseq}] app_rtt={rtt_ms:.2}ms | client_path={path} | {host_note}"
                    );
                }
                Some(other) => bail!("unexpected response: {other:?}"),
                None => break,
            }

            if args.count > 0 && seq >= args.count {
                break;
            }
            seq += 1;
            tokio::time::sleep(interval).await;
        }
    }

    let _ = send.finish();
    conn.close(0u32.into(), b"done");
    endpoint.close().await;
    Ok(())
}
