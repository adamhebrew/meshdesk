# Linux 纯中继服务器部署指南（TLS 1.3 反代与无域名公网 IP 模式）

MeshDesk 中继采用极简纯净架构：前置 Caddy 2.11 TLS 1.3 反代 + 内网纯 `iroh-relay` 容器，彻底移除 Web 管理台、Python 运行时与非必要端口暴露面。

## 支持的三种标准 TLS 部署模式

| 模式（`RELAY_TLS_MODE`） | 适用场景 | 所需端口 | 客户端配置 |
| :--- | :--- | :--- | :--- |
| **`domain`（默认）** | 已有公网域名并已解析至本机 | TCP `80` + `443` | 填 `https://<域名>`，零额外证书配置 |
| **`ip-acme`（无域名 · 公网 IP 短周期证书）** | 无域名，但服务器 **TCP 80 / 443 可正常放行**（海外云或已放行 80/443 的公网机） | TCP `80` + `443` | 填 `https://<公网IP>`，零额外证书配置（Let's Encrypt 6 天短周期 IP SAN 证书，Caddy 2.11 自动续期） |
| **`private-ca`（无域名 · 私有 CA + 自定义端口）** | 无域名且 **80/443 受国内云备案拦截**（如腾讯云/阿里云国内地域） | 仅需自定义 TCP 端口（推荐 `8443`） | 填 `https://<公网IP>:8443` 并在「设置 → 网络与中继」导入 `ca.crt`（或粘贴 PEM） |

> 安全底线：无论哪种模式，MeshDesk 客户端均严格执行完整的 X.509 证书链、IP/DNS SAN 与有效期校验，不提供跳过 TLS 校验的开关。

## 安全与最小暴露面特性

- 关闭 `8080`/`3340` 裸端口与 `7842/udp` 暴露；前置 Caddy **仅**对携带合法 `Upgrade: websocket` 的 `/relay` 路径透传至内网纯中继，关闭公网 `/ping` 与 `/generate_204` 透传。
- 根路径 `/` 与非 WebSocket 探测请求均返回中性静态页并剥离 `Server` 响应头。

## 单文件拉取并启动（推荐）

`docker-compose.yml` 已通过 `dockerfile_inline` 内嵌纯 `iroh-relay` 与 Caddy 2.11 多模式反代配置（要求 Docker Compose v2.17+）：

```bash
mkdir -p meshdesk-relay && cd meshdesk-relay
curl -fLO https://github.com/adamhebrew/meshdesk/releases/latest/download/docker-compose.yml
```

### 模式 1：有域名（`RELAY_TLS_MODE=domain`，默认）

```bash
cat > .env << 'ENVEOF'
RELAY_TLS_MODE=domain
RELAY_DOMAIN=sync.example.com
RELAY_EMAIL=ops@example.com
RELAY_TLS_PORT=443
RELAY_HTTP_PORT=80
RELAY_ALLOWLIST=
ENVEOF

docker compose up -d --build
```

### 模式 2：无域名公网 IP · Let's Encrypt 短周期 IP 证书（`RELAY_TLS_MODE=ip-acme`）

要求服务器公网 TCP `80` 与 `443` 未被云厂商或运营商拦截：

```bash
cat > .env << 'ENVEOF'
RELAY_TLS_MODE=ip-acme
RELAY_DOMAIN=<你的公网IP>
RELAY_EMAIL=ops@example.com
RELAY_TLS_PORT=443
RELAY_HTTP_PORT=80
RELAY_ALLOWLIST=
ENVEOF

docker compose up -d --build
```

客户端只需在「设置 → 网络与中继」填写 `https://<你的公网IP>`，无需导入任何证书。

### 模式 3：无域名公网 IP · 私有 Root CA + 自定义端口（`RELAY_TLS_MODE=private-ca`，国内云推荐）

1. 在服务器生成私有 Root CA 与带 `SAN=IP:<公网IP>` 的服务端证书（可复用已有 `ca.crt`）：

```bash
sh gen_ip_ca_cert.sh <你的公网IP> ./certs
```

2. 创建 `.env`（推荐监听 `8443`，并在云安全组放行 TCP `8443`）：

```bash
cat > .env << 'ENVEOF'
RELAY_TLS_MODE=private-ca
RELAY_TLS_PORT=8443
RELAY_ALLOWLIST=
ENVEOF

docker compose up -d --build
```

3. 将 `./certs/ca.crt`（**仅分发 `ca.crt`，切勿外泄 `ca.key`**）复制到桌面端，在 MeshDesk「设置 → 网络与中继」：
   - 中继地址填写：`https://<你的公网IP>:8443`
   - 私有中继根 CA 证书：填写本地 `ca.crt` 路径，或展开「粘贴私有 CA PEM 证书并导入」直接粘贴 `ca.crt` 内容
   - 点击「测试中继连接」验证 WebSocket `/relay` 握手，通过后点击底部「保存并应用」并重启客户端生效。

## 客户端连通性自检

由于公网 `/ping` 与 `/generate_204` 已关闭，请在桌面端使用内置 WebSocket `/relay` 握手自检验证中继可用性与延迟：

```bash
# 域名 / 公网 IP ACME 模式
meshdesk --check-relay --relay-url https://sync.example.com

# 无域名私有 CA 模式
meshdesk --check-relay --relay-url https://<你的公网IP>:8443 --relay-ca-cert ./ca.crt
```

## 中继容器资源占用硬限制

| 维度 | 硬限制策略（Docker / systemd） |
| :--- | :--- |
| **CPU** | `cpus: 1.0`（systemd `CPUQuota=100%`）；`TOKIO_WORKER_THREADS=2` |
| **内存** | `mem_limit: 192m`（禁 swap，systemd `MemoryMax=256M`）；`pids_limit: 64` |
| **磁盘** | Docker `json-file` 日志轮转上限 `10m × 3`（最多 `30 MB`）；`/tmp` 限制 `16 MB` tmpfs；`strip` 精简中继二进制 |
