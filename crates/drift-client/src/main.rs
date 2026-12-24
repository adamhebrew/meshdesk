use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::Parser;
use drift_proto::{ALPN, ControlMessage, read_frame, write_frame};
use drift_transport::{
    TransportConfig, bind_endpoint,
    path::{ActivePathKind, inspect_active_path},
    resolve_target_addr,
};
use iroh::RelayUrl;
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::info;

/// 主控端 CLI（Phase 1：P2P 连通性验证、打洞路径观测与交互式/周期 Echo 测速）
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

    /// 自动探测次数（0 表示持续运行直到 Ctrl+C；仅在非交互模式下生效）
    #[arg(long, default_value_t = 10)]
    count: u64,

    /// 每次 Ping 间隔（毫秒）
    #[arg(long, default_value_t = 1000)]
    interval_ms: u64,

    /// 进入交互式文本 Echo 模式（从标准输入逐行发送并回显）
    #[arg(long, default_value_t = false)]
    interactive: bool,
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "drift_client=info,drift_transport=info".into()),
        )
        .init();

    let args = Args::parse();

    let cfg = TransportConfig {
        key_path: Some(args.key_path.clone()),
        relay_url: args.relay_url.clone(),
        enable_n0_discovery: args.enable_n0_discovery,
        alpns: vec![],
    };

    let endpoint = bind_endpoint(&cfg).await?;
    endpoint.online().await;

    let my_id = endpoint.id();
    info!(%my_id, "drift-client online");

    let target = resolve_target_addr(
        args.ticket.as_deref(),
        args.peer_id.as_deref(),
        args.relay_url.as_ref(),
    )?;

    info!(target_id = %target.id, "connecting to drift-host...");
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

    let (mut send, mut recv) = conn.open_bi().await.context("failed to open control bi-stream")?;
    let mut last_kind = initial_path.kind;

    if args.interactive {
        println!("Interactive echo mode. Type a line and press Enter (Ctrl+D to quit):");
        let stdin = BufReader::new(tokio::io::stdin());
        let mut lines = stdin.lines();
        let mut seq = 1u64;

        while let Some(line) = lines.next_line().await? {
            let t0 = Instant::now();
            let req = ControlMessage::Ping {
                seq,
                sent_at_us: now_us(),
                payload: line,
            };
            write_frame(&mut send, &req).await?;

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
                Some(other) => println!("unexpected response: {other:?}"),
                None => {
                    println!("host closed control stream");
                    break;
                }
            }
            seq += 1;
        }
    } else {
        let interval = Duration::from_millis(args.interval_ms);
        let mut seq = 1u64;

        loop {
            let t0 = Instant::now();
            let req = ControlMessage::Ping {
                seq,
                sent_at_us: now_us(),
                payload: format!("ping-{seq}"),
            };
            write_frame(&mut send, &req).await?;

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
                            println!(
                                ">>> HOLE PUNCH UPGRADE: {last_kind} -> DIRECT ({path})"
                            );
                        } else {
                            println!(">>> PATH SWITCHED: {last_kind} -> {} ({path})", path.kind);
                        }
                        last_kind = path.kind;
                    }
                    println!(
                        "[#{rseq}] app_rtt={rtt_ms:.2}ms | client_path={path} | {host_note}"
                    );
                }
                Some(other) => println!("unexpected response: {other:?}"),
                None => {
                    println!("host closed control stream");
                    break;
                }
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
