# Linux 纯中继服务器部署指南（443 隐蔽反代）

MeshDesk 中继采用极简纯净架构：前置 Caddy 443 TLS 1.3 反代 + 内网纯 `iroh-relay` 容器，彻底移除 Web 管理台、Python 运行时与非必要端口暴露面。

## 防火墙端口与抗企业 DPI 特性

- 仅需放行 **TCP 80**（Let's Encrypt ACME 自动证书校验）与 **TCP 443**（TLS 1.3）。
- 已关闭 `8080`/`3340` 裸端口与 `7842/udp` 暴露；前置 Caddy **仅**对携带合法 `Upgrade: websocket` 的 `/relay` 路径透传至内网纯中继，已关闭公网 `/ping` 与 `/generate_204` 透传以消除中继指纹。
- 根路径 `/` 与非 WebSocket 探测请求均返回中性静态页并剥离 `Server` 响应头。
- 建议使用中性业务域名前缀（如 `sync.example.com`、`static.example.com`），避免 `relay.` 或 `meshdesk.`。

## 单文件拉取并启动（推荐）

`docker-compose.yml` 已通过 `dockerfile_inline` 内嵌纯 `iroh-relay` 与 Caddy 隐蔽反代配置（要求 Docker Compose v2.17+）：

```bash
mkdir -p meshdesk-relay && cd meshdesk-relay
curl -fLO https://github.com/adamhebrew/meshdesk/releases/latest/download/docker-compose.yml
```

在同目录创建 `.env`：

```bash
cat > .env << 'ENVEOF'
RELAY_DOMAIN=sync.example.com
RELAY_EMAIL=ops@example.com
# 可选：逗号分隔的 Ed25519 Endpoint ID 白名单
RELAY_ALLOWLIST=
ENVEOF
```

构建并后台启动：

```bash
docker compose up -d --build
docker compose logs -f meshdesk-proxy meshdesk-relay
```

## 客户端连通性自检

由于公网 `/ping` 与 `/generate_204` 已关闭，请在桌面端使用内置 WebSocket `/relay` 握手自检验证中继可用性与延迟：

```bash
meshdesk --check-relay --relay-url https://sync.example.com
```

## 中继容器资源占用硬限制

| 维度 | 硬限制策略（Docker / systemd） |
| :--- | :--- |
| **CPU** | `cpus: 1.0`（systemd `CPUQuota=100%`）；`TOKIO_WORKER_THREADS=2` |
| **内存** | `mem_limit: 256m`（禁 swap，systemd `MemoryMax=256M`）；`pids_limit: 128` |
| **磁盘** | Docker `json-file` 日志轮转上限 `10m × 3`（最多 `30 MB`）；`/tmp` 限制 `32 MB` tmpfs；`strip` 精简中继二进制 |
