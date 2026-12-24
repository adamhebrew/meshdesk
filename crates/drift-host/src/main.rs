use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::Parser;
use drift_proto::{ALPN, ControlMessage, read_frame, write_frame};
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
use tracing::{info, warn};

/// 被控端守护进程（Phase 1：P2P 连通性、打洞升级与 Echo 延迟验证）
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
}

#[derive(Debug, Clone)]
struct EchoHandler {
    allow_peers: Arc<HashSet<EndpointId>>,
}

impl ProtocolHandler for EchoHandler {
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
                    info!(%peer_id, "hole punch succeeded: traffic now flows DIRECT P2P");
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
                ControlMessage::Pong { .. } => {
                    warn!(%peer_id, "ignoring unexpected pong on host");
                }
            }
        }

        let _ = send.finish();
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "drift_host=info,drift_transport=info".into()),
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
    println!("Ticket      : {ticket}");
    println!("============================================================");

    let handler = EchoHandler {
        allow_peers: Arc::new(allow_peers),
    };
    let router = Router::builder(endpoint)
        .accept(ALPN, handler)
        .spawn();

    tokio::signal::ctrl_c().await?;
    info!("shutting down drift-host...");
    router.shutdown().await?;
    Ok(())
}
