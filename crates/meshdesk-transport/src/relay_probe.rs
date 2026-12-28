//! 纯 WebSocket `/relay` 中继连通性自检（不依赖已关闭的公网 `/ping` 或 `/generate_204` 探针路径）。

use std::time::{Duration, Instant};

use iroh::{Endpoint, RelayMap, RelayMode, RelayUrl, endpoint::presets};

/// 中继连通性自检结果。
#[derive(Debug, Clone)]
pub struct RelayProbeResult {
    pub relay_url: String,
    pub reachable: bool,
    pub latency_ms: u64,
    pub detail: String,
}

/// 通过真实 `iroh::Endpoint` 完成 TLS + WebSocket `/relay` 握手，验证目标中继是否可达。
pub async fn probe_relay_connectivity(relay_url: &RelayUrl, timeout: Duration) -> RelayProbeResult {
    let url_str = relay_url.to_string();
    let started = Instant::now();
    let relay_map = RelayMap::from_iter([relay_url.clone()]);
    let bind_res = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Custom(relay_map))
        .bind()
        .await;

    let endpoint = match bind_res {
        Ok(ep) => ep,
        Err(err) => {
            return RelayProbeResult {
                relay_url: url_str,
                reachable: false,
                latency_ms: started.elapsed().as_millis() as u64,
                detail: format!("创建本地探测端点失败：{err}"),
            };
        }
    };

    let online_res = tokio::time::timeout(timeout, endpoint.online()).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let has_relay = endpoint.addr().relay_urls().next().is_some();
    endpoint.close().await;

    match online_res {
        Ok(()) if has_relay => RelayProbeResult {
            relay_url: url_str,
            reachable: true,
            latency_ms: elapsed_ms,
            detail: format!("WebSocket /relay 握手成功（{elapsed_ms} ms）"),
        },
        Ok(()) => RelayProbeResult {
            relay_url: url_str,
            reachable: false,
            latency_ms: elapsed_ms,
            detail: "端点已上线但未获取到有效中继路由".to_string(),
        },
        Err(_) => {
            let is_https = relay_url.scheme() == "https";
            let is_raw_ip = relay_url
                .host_str()
                .and_then(|h| h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok())
                .is_some();
            let detail = if is_https && is_raw_ip {
                format!(
                    "连接中继超时（>{} ms）：检测到 https:// 裸 IP，公网 TLS 证书通常仅支持域名；请改用已解析域名 https://<域名> 或 HTTP 直连 http://<IP>:3340",
                    timeout.as_millis()
                )
            } else if is_https {
                format!(
                    "连接中继超时（>{} ms）：请检查域名解析、443 端口 TLS 证书与 /relay WebSocket 反代",
                    timeout.as_millis()
                )
            } else {
                format!(
                    "连接中继超时（>{} ms）：请检查中继服务是否已启动及 3340 端口防火墙/安全组是否放行",
                    timeout.as_millis()
                )
            };
            RelayProbeResult {
                relay_url: url_str,
                reachable: false,
                latency_ms: elapsed_ms,
                detail,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn probe_unreachable_local_relay_times_out_cleanly() {
        let local_addr = format!("http://{}:{}", "127.0.0.1", 1);
        let url: RelayUrl = local_addr.parse().unwrap();
        let res = probe_relay_connectivity(&url, Duration::from_millis(350)).await;
        assert!(!res.reachable);
        assert_eq!(res.relay_url, url.to_string());
    }
}
