pub mod config;
pub mod identity;
pub mod keystore;
pub mod path;
pub mod relay_ca;
pub mod relay_probe;
pub mod storage;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl,
    endpoint::{IdleTimeout, QuicTransportConfig, presets},
};
use iroh_mdns_address_lookup::MdnsAddressLookup;
pub use iroh_tickets::endpoint::EndpointTicket;

/// NAT 保活探测周期（15 秒）：防止家用/企业路由器在静止画面期间回收 UDP NAT 映射。
pub const QUIC_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// QUIC 连接最大空闲超时（45 秒）：覆盖短暂网络切换窗口，同时避免死连接永久挂起。
pub const QUIC_MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

/// QUIC 不可靠数据报（MouseMove 低延迟通道）收发有界缓冲（64 KiB，防队列膨胀）。
pub const QUIC_DATAGRAM_BUFFER_BYTES: usize = 64 * 1024;

/// 构造 MeshDesk 统一的 QUIC 传输参数（强化 NAT 保活、死连接收敛与低延迟 Datagram 通道）。
pub fn default_quic_transport_config() -> QuicTransportConfig {
    let mut builder = QuicTransportConfig::builder()
        .keep_alive_interval(QUIC_KEEP_ALIVE_INTERVAL)
        .datagram_receive_buffer_size(Some(QUIC_DATAGRAM_BUFFER_BYTES))
        .datagram_send_buffer_size(QUIC_DATAGRAM_BUFFER_BYTES);
    if let Ok(idle) = IdleTimeout::try_from(QUIC_MAX_IDLE_TIMEOUT) {
        builder = builder.max_idle_timeout(Some(idle));
    }
    builder.build()
}

/// 构建 `iroh::Endpoint` 的统一配置。
#[derive(Debug, Clone)]
pub struct TransportConfig {
    /// 持久化私钥路径（不指定则每次启动生成临时身份）
    pub key_path: Option<PathBuf>,
    /// 自建 `iroh-relay` 地址（支持域名 HTTPS、公网 IP ACME、私有 CA HTTPS 或本地开发地址）
    pub relay_url: Option<RelayUrl>,
    /// 可选：私有中继自定义根 CA 证书（PEM 格式，`.crt`/`.pem`）路径
    pub relay_ca_cert: Option<PathBuf>,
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
        // 严格私有模式：不外连 n0 公共发现服务，仅通过自建 Relay + 局域网 mDNS 完成发现与打洞
        Endpoint::builder(presets::Minimal)
    } else {
        Endpoint::builder(presets::N0)
    };

    builder = builder
        .secret_key(secret_key)
        .transport_config(default_quic_transport_config())
        .address_lookup(MdnsAddressLookup::builder());

    if let Some(relay_url) = &cfg.relay_url {
        let relay_map = RelayMap::from_iter([relay_url.clone()]);
        builder = builder.relay_mode(RelayMode::Custom(relay_map));
    }

    if let Some(tls_cfg) = relay_ca::build_relay_ca_tls_config(
        cfg.relay_ca_cert.as_deref(),
        cfg.enable_n0_discovery,
    )? {
        builder = builder.ca_tls_config(tls_cfg);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_quic_transport_config_builds_cleanly() {
        let _cfg = default_quic_transport_config();
        assert!(QUIC_KEEP_ALIVE_INTERVAL < QUIC_MAX_IDLE_TIMEOUT);
    }

    #[tokio::test]
    async fn bind_endpoint_in_private_mode_succeeds_with_mdns_and_keepalive() -> Result<()> {
        let relay_str = format!("http://{}:{}", "127.0.0.1", 3340);
        let relay: RelayUrl = relay_str.parse()?;
        let ep = bind_endpoint(&TransportConfig {
            key_path: None,
            relay_url: Some(relay),
            relay_ca_cert: None,
            enable_n0_discovery: false,
            alpns: vec![b"/meshdesk/test".to_vec()],
        })
        .await?;
        let _ticket = format_ticket(&ep);
        ep.close().await;
        Ok(())
    }
}
