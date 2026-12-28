//! 纯 WebSocket `/relay` 中继连通性自检（不依赖已关闭的公网 `/ping` 或 `/generate_204` 探针路径）。

use std::path::Path;
use std::time::{Duration, Instant};

use iroh::{Endpoint, RelayMap, RelayMode, RelayUrl, endpoint::presets};

use crate::relay_ca::build_relay_ca_tls_config;

/// 中继连通性自检结果。
#[derive(Debug, Clone)]
pub struct RelayProbeResult {
    pub relay_url: String,
    pub reachable: bool,
    pub latency_ms: u64,
    pub detail: String,
}

/// 通过真实 `iroh::Endpoint` 完成 TLS + WebSocket `/relay` 握手，验证目标中继是否可达（默认系统/内置根 CA）。
pub async fn probe_relay_connectivity(relay_url: &RelayUrl, timeout: Duration) -> RelayProbeResult {
    probe_relay_connectivity_with_ca(relay_url, None, timeout).await
}

/// 通过真实 `iroh::Endpoint` 完成 TLS + WebSocket `/relay` 握手，支持注入私有根 CA 证书。
pub async fn probe_relay_connectivity_with_ca(
    relay_url: &RelayUrl,
    ca_cert_path: Option<&Path>,
    timeout: Duration,
) -> RelayProbeResult {
    let url_str = relay_url.to_string();
    let started = Instant::now();
    let relay_map = RelayMap::from_iter([relay_url.clone()]);
    let mut builder = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Custom(relay_map));

    match build_relay_ca_tls_config(ca_cert_path, false) {
        Ok(Some(tls_cfg)) => {
            builder = builder.ca_tls_config(tls_cfg);
        }
        Ok(None) => {}
        Err(err) => {
            return RelayProbeResult {
                relay_url: url_str,
                reachable: false,
                latency_ms: started.elapsed().as_millis() as u64,
                detail: format!("加载私有中继 CA 证书失败：{err}"),
            };
        }
    }

    let endpoint = match builder.bind().await {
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
            let detail = if is_https && is_raw_ip && ca_cert_path.is_none() {
                format!(
                    "连接中继超时（>{} ms）：检测到 HTTPS 裸 IP 且未配置私有 CA；若服务端使用私有 CA 证书请导入 ca.crt，若使用 Let's Encrypt IP 证书请确认 80/443 已放行",
                    timeout.as_millis()
                )
            } else if is_https && ca_cert_path.is_some() {
                format!(
                    "连接中继超时（>{} ms）：已加载私有 CA 证书，请确认服务端端口已放行、证书 SAN 包含该 IP 且证书未过期",
                    timeout.as_millis()
                )
            } else if is_https {
                format!(
                    "连接中继超时（>{} ms）：请检查域名解析、TLS 端口证书与 /relay WebSocket 反代",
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

    #[tokio::test]
    async fn probe_rejects_missing_ca_cert_immediately() {
        let local_tls = format!("https://{}:{}", "127.0.0.1", 8443);
        let url: RelayUrl = local_tls.parse().unwrap();
        let missing = Path::new("/nonexistent/meshdesk-missing-ca.crt");
        let res =
            probe_relay_connectivity_with_ca(&url, Some(missing), Duration::from_secs(2)).await;
        assert!(!res.reachable);
        assert!(res.detail.contains("加载私有中继 CA 证书失败"));
    }
}
