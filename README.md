# drift

基于 `iroh`（QUIC + NAT 穿透）与自建 `iroh-relay` 的自研低延迟远控工具。

当前处于 **Phase 1**：完成 Cargo workspace 脚手架、Linux VPS 自建 `iroh-relay` 部署模板，以及 Windows / macOS 双平台主控端与被控端的 P2P 打洞连通性、直连升级观测与延迟验证。

## 目标平台矩阵

| 组件 | 目标平台 | 职责与后续媒体后端 |
| :--- | :--- | :--- |
| `iroh-relay` | **Linux**（VPS） | 443 TLS 信令协调 + UDP 受限时的加密中继兜底（支持 Docker Compose 与原生 systemd） |
| `drift-host` | **Windows** | 被控端：Phase 2 接入 DXGI/WGC 采集 + NVENC / Media Foundation 硬件编码 |
| `drift-client` | **Windows / macOS** | 主控端：Phase 2 按平台分别接入 D3D11VA/DXGI（Windows）与 VideoToolbox/Metal（macOS）零拷贝解码呈现 |

## 目录结构

```text
.
├── Cargo.toml
├── deploy/relay/
│   ├── docker-compose.yml    # Linux VPS Docker 一键部署官方 iroh-relay
│   ├── drift-relay.service   # Linux VPS 原生 systemd 部署单元（非 root 绑定 80/443）
│   └── relay.toml.example    # 生产配置模板（443 TLS + 节点白名单 + 限流）
└── crates/
    ├── drift-proto/          # 共享 ALPN 与控制流帧编解码
    ├── drift-transport/      # iroh Endpoint 封装、持久化私钥、路径状态观测（DIRECT/RELAY）
    ├── drift-media/          # Windows / macOS 跨平台编解码与呈现 trait 边界（Phase 2 实现）
    ├── drift-host/           # 被控端（Windows），支持客户端白名单校验
    └── drift-client/         # 主控端（Windows / macOS），支持自动 Ping 与交互式 Echo
```

## 第一步：在 Linux VPS 部署自建 `iroh-relay`

将域名解析到 Linux VPS 公网 IP，并在防火墙放行 **TCP 80 / 443** 与 **UDP 7842**。

### 方式 A：Docker Compose（推荐）

```bash
cd deploy/relay
cp relay.toml.example relay.toml
# 编辑 relay.toml，填入你的域名与邮箱
docker compose up -d
```

### 方式 B：Linux 原生 systemd

```bash
# 将编译或下载好的 iroh-relay 放到 /usr/local/bin/iroh-relay
sudo useradd --system --no-create-home --shell /usr/sbin/nologin iroh-relay
sudo mkdir -p /etc/drift-relay /var/lib/drift-relay
sudo cp deploy/relay/relay.toml.example /etc/drift-relay/relay.toml
sudo chown -R iroh-relay:iroh-relay /var/lib/drift-relay
sudo cp deploy/relay/drift-relay.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now drift-relay
```

> 本地开发联调阶段若暂未部署 VPS，也可直接跑一个开发模式 relay：
> `docker run --rm -p 3340:3340 n0computer/iroh-relay:v1.7.0 --dev`

## 第二步：编译并运行双端连通性验证（Windows / macOS）

需要 Rust 1.91+（`edition = "2024"`）。

### 1. 启动被控端（Windows）

```powershell
cargo run -p drift-host -- --relay-url <YOUR_RELAY_URL>
```

启动后会持久化私钥到 `host.key`，并打印固定 `Endpoint ID` 和 `Ticket`。

### 2. 启动主控端（Windows 或 macOS）

使用 `Ticket` 连接（适合首次验证）：

```bash
cargo run -p drift-client -- --relay-url <YOUR_RELAY_URL> --ticket <HOST_TICKET>
```

或使用固定 `Endpoint ID` + 自建 Relay（日常使用，无需每次复制 Ticket）：

```bash
cargo run -p drift-client -- --relay-url <YOUR_RELAY_URL> --peer-id <HOST_ENDPOINT_ID>
```

开启交互式文本回显模式（Windows 与 macOS 均兼容）：

```bash
cargo run -p drift-client -- --relay-url <YOUR_RELAY_URL> --peer-id <HOST_ENDPOINT_ID> --interactive
```

### 3. 观察打洞结果

客户端每次回显都会打印两端观测到的活跃传输路径：
- `RELAY (...)`：当前通过自建 Linux VPS 中继转发（建连初期或 UDP 完全受限时的兜底路径）。
- `DIRECT (...)`：NAT 打洞成功，后续视频/控制流量点对点直连，不再经过 VPS；切换时会输出 `>>> HOLE PUNCH UPGRADE`。

## 第三步：锁定白名单（上线必做）

首次运行后，把 `drift-host` 和各台 `drift-client`（Windows / macOS）打印的 `Endpoint ID` 填入：
1. Linux VPS 上 `relay.toml` 的 `[access].allowlist`，防止第三方蹭用你的中继带宽；
2. `drift-host` 启动参数 `--allow-peer <CLIENT_ENDPOINT_ID>`（可重复传入多个主控端 ID），拒绝未授权节点接入。
