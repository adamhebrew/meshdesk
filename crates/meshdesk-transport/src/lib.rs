pub mod config;
pub mod identity;
pub mod path;
pub mod storage;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl, endpoint::presets,
};
use iroh_tickets::endpoint::EndpointTicket;

/// 构建 `iroh::Endpoint` 的统一配置。
#[derive(Debug, Clone)]
pub struct TransportConfig {
    /// 持久化私钥路径（不指定则每次启动生成临时身份）
    pub key_path: Option<PathBuf>,
    /// 自建 `iroh-relay` 地址（传入自托管域名或本地开发监听地址）
    pub relay_url: Option<RelayUrl>,
    /// 是否启用 n0 官方公共地址发现（自建私有部署时默认关闭，避免外连公共基础设施）
    pub enable_n0_discovery: bool,
    /// 服务端需要声明接受的 ALPN 列表（客户端可留空）
    pub alpns: Vec<Vec<u8>>,
}

/// 按配置创建并绑定 `iroh::Endpoint`。
pub async fn bind_endpoint(cfg: &TransportConfig) -> Result<Endpoint> {
    let secret_key = match &cfg.key_path {
        Some(path) => identity::load_or_generate_secret_key(path)?,
        None => iroh::SecretKey::generate(),
    };

    let mut builder = if cfg.relay_url.is_some() && !cfg.enable_n0_discovery {
        // 严格私有模式：不启用 n0 公共发现服务，仅通过自建 Relay 完成握手与打洞协调
        Endpoint::builder(presets::Minimal)
    } else {
        Endpoint::builder(presets::N0)
    };

    builder = builder.secret_key(secret_key);

    if let Some(relay_url) = &cfg.relay_url {
        let relay_map = RelayMap::from_iter([relay_url.clone()]);
        builder = builder.relay_mode(RelayMode::Custom(relay_map));
    }

    if !cfg.alpns.is_empty() {
        builder = builder.alpns(cfg.alpns.clone());
    }

    let endpoint = builder.bind().await.context("failed to bind iroh endpoint")?;
    Ok(endpoint)
}

/// 生成包含当前节点公钥、Relay 与直连候选地址的连接票据。
pub fn format_ticket(endpoint: &Endpoint) -> EndpointTicket {
    EndpointTicket::new(endpoint.addr())
}

/// 解析客户端目标地址：支持直接传入 `EndpointTicket`，或传入 `EndpointId` + `RelayUrl`。
pub fn resolve_target_addr(
    ticket: Option<&str>,
    peer_id: Option<&str>,
    relay_url: Option<&RelayUrl>,
) -> Result<EndpointAddr> {
    if let Some(raw_ticket) = ticket {
        let parsed: EndpointTicket = raw_ticket
            .trim()
            .parse()
            .context("failed to parse endpoint ticket")?;
        return Ok(parsed.endpoint_addr().clone());
    }

    let Some(raw_peer) = peer_id else {
        bail!("must specify either --ticket or --peer-id");
    };

    let id: EndpointId = identity::parse_endpoint_id(raw_peer)?;
    let addr = match relay_url {
        Some(url) => EndpointAddr::new(id).with_relay_url(url.clone()),
        None => EndpointAddr::new(id),
    };
    Ok(addr)
}
