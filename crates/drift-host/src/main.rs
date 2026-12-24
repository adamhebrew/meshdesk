use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use bytes::Bytes;
use clap::Parser;
use drift_media::{
    capture::ScreenCapturer,
    codec::H264Encoder,
    convert::compute_target_dims,
    freshness::FreshnessSlot,
    input::InputInjector,
};
use drift_proto::{
    ALPN, CODEC_H264, ControlMessage, FLAG_KEYFRAME, InputEvent, VideoFrameHeader, read_frame,
    write_frame, write_video_frame,
};
use drift_transport::{
    TransportConfig, bind_endpoint, format_ticket,
    identity::parse_endpoint_id,
    path::{ActivePathKind, inspect_active_path},
};
use iroh::{
    EndpointId, RelayUrl,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler, Router},
};
use tracing::{debug, error, info, warn};

/// 被控端守护进程（Phase 2：iroh P2P + 实时桌面采集/H.264 编码推流 + 键鼠回传注入）
#[derive(Debug, Parser)]
#[command(name = "drift-host", version)]
struct Args {
    /// 自建 iroh-relay URL（不传时回退至默认 n0 公共网络，便于本地联调）
    #[arg(long, env = "DRIFT_RELAY_URL")]
    relay_url: Option<RelayUrl>,

    /// 节点持久化私钥路径（固定 EndpointId，便于配置 relay 白名单）
    #[arg(long, env = "DRIFT_HOST_KEY", default_value = "host.key")]
    key_path: PathBuf,

    /// 允许接入的客户端 EndpointId 白名单（可重复传入；留空表示允许任意持有地址的客户端）
    #[arg(long = "allow-peer")]
    allow_peers: Vec<String>,

    /// 即使指定了自定义 relay，也同时开启 n0 公共发现服务
    #[arg(long, default_value_t = false)]
    enable_n0_discovery: bool,

    /// 仅观看模式：禁用远端键鼠输入注入
    #[arg(long, default_value_t = false)]
    no_input: bool,
}

struct OutgoingVideoFrame {
    header: VideoFrameHeader,
    payload: Bytes,
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

#[derive(Debug, Clone)]
struct SessionHandler {
    allow_peers: Arc<HashSet<EndpointId>>,
    allow_input: bool,
}

impl ProtocolHandler for SessionHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer_id = connection.remote_id();
        if !self.allow_peers.is_empty() && !self.allow_peers.contains(&peer_id) {
            warn!(%peer_id, "rejected unauthorized peer not in allowlist");
            return Err(AcceptError::from_err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "peer not in allowlist",
            )));
        }

        let initial_path = inspect_active_path(&connection);
        info!(%peer_id, path = %initial_path, "client connected");

        let (mut send, mut recv) = connection.accept_bi().await?;
        let mut last_kind = initial_path.kind;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let force_idr = Arc::new(AtomicBool::new(false));
        let mut stream_started = false;
        let mut input_tx: Option<mpsc::SyncSender<InputEvent>> = None;

        loop {
            let msg = match read_frame::<_, ControlMessage>(&mut recv).await {
                Ok(Some(m)) => m,
                Ok(None) => {
                    info!(%peer_id, "control stream closed by client");
                    break;
                }
                Err(err) => {
                    warn!(%peer_id, %err, "control stream read error");
                    break;
                }
            };

            let path = inspect_active_path(&connection);
            if path.kind != last_kind {
                info!(
                    %peer_id,
                    from = %last_kind,
                    to = %path.kind,
                    detail = %path,
                    "transport path changed"
                );
                if path.kind == ActivePathKind::Direct {
                    info!(%peer_id, "hole punch succeeded: video/control now flow DIRECT P2P");
                }
                last_kind = path.kind;
            }

            match msg {
                ControlMessage::Ping {
                    seq,
                    sent_at_us,
                    payload,
                } => {
                    let reply = ControlMessage::Pong {
                        seq,
                        sent_at_us,
                        payload,
                        host_note: format!("host_path={path}"),
                    };
                    if let Err(err) = write_frame(&mut send, &reply).await {
                        warn!(%peer_id, %err, "failed to send pong");
                        break;
                    }
                }
                ControlMessage::StartStream { max_width, fps } => {
                    if stream_started {
                        force_idr.store(true, Ordering::Relaxed);
                        continue;
                    }

                    let fps = fps.clamp(1, 60);
                    let capturer = match ScreenCapturer::primary() {
                        Ok(c) => c,
                        Err(err) => {
                            error!(%peer_id, %err, "failed to initialize screen capturer");
                            break;
                        }
                    };
                    let (screen_w, screen_h) = capturer.screen_dimensions();
                    let (enc_w, enc_h) =
                        compute_target_dims(screen_w as usize, screen_h as usize, max_width as usize);

                    info!(
                        %peer_id,
                        screen_w,
                        screen_h,
                        enc_w,
                        enc_h,
                        fps,
                        "starting screen capture and H.264 stream"
                    );

                    let info_msg = ControlMessage::StreamInfo {
                        width: enc_w as u16,
                        height: enc_h as u16,
                        fps,
                        codec: "h264".to_string(),
                        screen_width: screen_w,
                        screen_height: screen_h,
                    };
                    if let Err(err) = write_frame(&mut send, &info_msg).await {
                        warn!(%peer_id, %err, "failed to send stream info");
                        break;
                    }

                    // 启动独立键鼠注入线程
                    if self.allow_input {
                        let (tx, rx) = mpsc::sync_channel::<InputEvent>(256);
                        input_tx = Some(tx);
                        std::thread::Builder::new()
                            .name("drift-input-injector".to_string())
                            .spawn(move || {
                                let mut injector = match InputInjector::new(screen_w, screen_h) {
                                    Ok(inj) => inj,
                                    Err(err) => {
                                        warn!(%err, "input injector unavailable (check OS accessibility permissions)");
                                        return;
                                    }
                                };
                                while let Ok(ev) = rx.recv() {
                                    if let Err(err) = injector.apply(ev) {
                                        debug!(%err, "input event apply error");
                                    }
                                }
                            })
                            .ok();
                    }

                    // 有界新鲜度槽位（容量 1）：若网络阻塞则丢弃旧帧，绝不堆积缓冲延迟
                    let slot = FreshnessSlot::<OutgoingVideoFrame>::shared();

                    // 1) 采集 + H.264 编码线程
                    let cap_stop = Arc::clone(&stop_flag);
                    let cap_idr = Arc::clone(&force_idr);
                    let cap_slot = Arc::clone(&slot);
                    let frame_interval = Duration::from_secs_f64(1.0 / fps as f64);

                    std::thread::Builder::new()
                        .name("drift-capture-encode".to_string())
                        .spawn(move || {
                            let mut encoder = match H264Encoder::new(max_width as usize) {
                                Ok(e) => e,
                                Err(err) => {
                                    error!(%err, "failed to create H.264 encoder");
                                    return;
                                }
                            };

                            let mut frame_id = 1u64;
                            while !cap_stop.load(Ordering::Relaxed) {
                                let tick = Instant::now();
                                let captured = match capturer.capture() {
                                    Ok(f) => f,
                                    Err(err) => {
                                        warn!(%err, "screen capture error");
                                        std::thread::sleep(Duration::from_millis(50));
                                        continue;
                                    }
                                };

                                let need_idr = cap_idr.swap(false, Ordering::Relaxed);
                                match encoder.encode_rgba(
                                    &captured.rgba,
                                    captured.width,
                                    captured.height,
                                    need_idr,
                                ) {
                                    Ok(pkt) if !pkt.data.is_empty() => {
                                        let flags = if pkt.keyframe { FLAG_KEYFRAME } else { 0 };
                                        let header = VideoFrameHeader {
                                            frame_id,
                                            pts_us: now_us(),
                                            width: pkt.width,
                                            height: pkt.height,
                                            codec: CODEC_H264,
                                            flags,
                                            payload_len: pkt.data.len() as u32,
                                        };
                                        cap_slot.push(OutgoingVideoFrame {
                                            header,
                                            payload: pkt.data,
                                        });
                                        frame_id += 1;
                                    }
                                    Ok(_) => {}
                                    Err(err) => {
                                        warn!(%err, "H.264 encode failed");
                                    }
                                }

                                let elapsed = tick.elapsed();
                                if elapsed < frame_interval {
                                    std::thread::sleep(frame_interval - elapsed);
                                }
                            }
                            info!(
                                dropped = cap_slot.dropped_count(),
                                "capture/encode loop stopped"
                            );
                        })
                        .ok();

                    // 2) QUIC 每帧独立单向流发送任务（消除队头阻塞）
                    let tx_conn = connection.clone();
                    let tx_stop = Arc::clone(&stop_flag);
                    let tx_slot = Arc::clone(&slot);
                    tokio::spawn(async move {
                        while !tx_stop.load(Ordering::Relaxed) {
                            let slot_ref = Arc::clone(&tx_slot);
                            let next = tokio::task::spawn_blocking(move || {
                                slot_ref.wait_take_timeout(Duration::from_millis(100))
                            })
                            .await
                            .ok()
                            .flatten();

                            let Some(frame) = next else {
                                continue;
                            };

                            match tx_conn.open_uni().await {
                                Ok(mut uni) => {
                                    if let Err(err) =
                                        write_video_frame(&mut uni, &frame.header, &frame.payload)
                                            .await
                                    {
                                        debug!(%err, "failed to write video uni-stream");
                                        break;
                                    }
                                    let _ = uni.finish();
                                }
                                Err(err) => {
                                    debug!(%err, "connection closed while opening video stream");
                                    break;
                                }
                            }
                        }
                    });

                    stream_started = true;
                }
                ControlMessage::RequestKeyframe => {
                    debug!(%peer_id, "keyframe requested by client");
                    force_idr.store(true, Ordering::Relaxed);
                }
                ControlMessage::Input(ev) => {
                    if let Some(tx) = &input_tx {
                        let _ = tx.try_send(ev);
                    }
                }
                ControlMessage::Pong { .. } | ControlMessage::StreamInfo { .. } => {
                    debug!(%peer_id, "ignoring client-bound message on host");
                }
            }
        }

        stop_flag.store(true, Ordering::Relaxed);
        drop(input_tx);
        let _ = send.finish();
        info!(%peer_id, "client session ended");
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "drift_host=info,drift_transport=info,drift_media=info".into()),
        )
        .init();

    let args = Args::parse();

    let mut allow_peers = HashSet::new();
    for raw in &args.allow_peers {
        allow_peers.insert(parse_endpoint_id(raw)?);
    }

    let cfg = TransportConfig {
        key_path: Some(args.key_path.clone()),
        relay_url: args.relay_url.clone(),
        enable_n0_discovery: args.enable_n0_discovery,
        alpns: vec![ALPN.to_vec()],
    };

    let endpoint = bind_endpoint(&cfg).await?;
    endpoint.online().await;

    let endpoint_id = endpoint.id();
    let ticket = format_ticket(&endpoint);

    println!("============================================================");
    println!(
        "drift-host ready ({}/{})",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("Endpoint ID : {endpoint_id}");
    if let Some(relay) = &args.relay_url {
        println!("Custom Relay: {relay}");
    } else {
        println!("Relay Mode  : default (n0 public)");
    }
    if allow_peers.is_empty() {
        println!("Allowlist   : open (use --allow-peer <ID> to restrict)");
    } else {
        println!("Allowlist   : {} peer(s)", allow_peers.len());
    }
    println!(
        "Input Ctrl  : {}",
        if args.no_input { "disabled (view-only)" } else { "enabled" }
    );
    println!("Ticket      : {ticket}");
    println!("============================================================");

    let handler = SessionHandler {
        allow_peers: Arc::new(allow_peers),
        allow_input: !args.no_input,
    };
    let router = Router::builder(endpoint)
        .accept(ALPN, handler)
        .spawn();

    tokio::signal::ctrl_c().await?;
    info!("shutting down drift-host...");
    router.shutdown().await?;
    Ok(())
}
