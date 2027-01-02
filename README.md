# MeshDesk

基于 `iroh`（QUIC + NAT 穿透）与自建 Linux `iroh-relay` 的**自托管、低延迟跨平台远程桌面工具**。

`v1.3.0` · `Rust Edition 2024` · `MIT OR Apache-2.0` · `Windows x86_64 / ARM64` · `macOS arm64` · `Linux Relay`

采用**端侧纯原生单窗口 C/S + 纯净隐蔽 443 中继**架构：
- **原生桌面端（C/S，无浏览器 / 无本地 Web 服务）**：单一原生 `eframe (glow)` 窗口集成本机被控服务与多标签主控控制台，提供 macOS（Apple Silicon）`.dmg` 与 Windows（`x86_64` / `ARM64`）`.exe` 安装程序；支持端侧短指纹（`MD-XXXX-XXXX`）与设备簿别名直连。
- **Linux 纯中继服务器（443 隐蔽反代）**：单文件 `docker-compose.yml` 一键部署纯 `iroh-relay` + Caddy 443 反代，仅开放 TCP 80/443，仅透传合法 WebSocket `/relay`（关闭公网 `/ping` 与 `/generate_204`），根路径返回中性静态页抵御企业 DPI 与主动探测。

## 架构概览

```mermaid
flowchart LR
    A["设备 A (Windows / macOS arm64)<br/>原生 C/S 桌面应用 MeshDesk (Host + Client)"]
    B["设备 B (Windows / macOS arm64)<br/>原生 C/S 桌面应用 MeshDesk (Host + Client)"]
    P["Caddy 443 隐蔽反代 (meshdesk-proxy)<br/>纯 TCP 443 TLS 1.3 · 静态页伪装"]
    R["纯中继容器 (meshdesk-relay)<br/>仅内网 :3340 · 无管理台 · 无 UDP"]

    A <-->|"1. TCP 443 WebSocket /relay (RELAY)"| P
    B <-->|"1. TCP 443 WebSocket /relay (RELAY)"| P
    P <-->|"容器内网透传"| R
    A <==>|"2. 局域网/直连 P2P (DIRECT)<br/>视频 / 音频 / 键鼠 / 文件"| B
```

| 通道 ALPN（中性标识，服务端双栈兼容旧版） | 作用 | 特性 |
| :--- | :--- | :--- |
| `/sync-media/v2`（回退 `/sync-media/v1`、兼容 `/meshdesk/v1`） | 控制信令、键鼠输入、剪贴板、会话聊天、H.264 视频帧 | v2 紧凑二进制控制帧（含 `ChatText` 前向兼容 tag）+ QUIC Datagram 10B 鼠标快车道 + 4 路并发单向视频流 |
| `/sync-stream/v1`（兼容 `/meshdesk/audio/v1`） | 实时桌面音频回传 | 独立连接与单向流，每 20ms 一包 IMA ADPCM，与画面彻底隔离 |
| `/sync-blob/v1`（兼容 `/meshdesk/file/v1`） | 共享目录文件/目录上传、下载与递归列表 | 独立连接，64 KiB 流式分块 + `.meshdesk.part` 断点续传 + 视频 RTT 感知节流 + 端到端 CRC32 校验 |

## 快速开始

### 1. 下载最新稳定版产物（当前 `v1.3.0`）

- **最新 Release 总览页**：[https://github.com/adamhebrew/meshdesk/releases/latest](https://github.com/adamhebrew/meshdesk/releases/latest)
- **云端构建进度**：[https://github.com/adamhebrew/meshdesk/actions/workflows/release.yml](https://github.com/adamhebrew/meshdesk/actions/workflows/release.yml)

| 平台 / 用途 | 文件名与直链（自动指向最新版） | 说明 |
| :--- | :--- | :--- |
| **Windows（`x86_64`）** | [`MeshDesk-Setup-windows-x86_64.exe`](https://github.com/adamhebrew/meshdesk/releases/latest/download/MeshDesk-Setup-windows-x86_64.exe) | C/S 原生桌面安装程序（含 `MeshDeskService` 系统服务选项与卸载程序） |
| **Windows（`ARM64`）** | [`MeshDesk-Setup-windows-arm64.exe`](https://github.com/adamhebrew/meshdesk/releases/latest/download/MeshDesk-Setup-windows-arm64.exe) | Windows on ARM 原生桌面安装程序，双端一体 |
| **macOS Apple Silicon** | [`MeshDesk-macos-arm64.dmg`](https://github.com/adamhebrew/meshdesk/releases/latest/download/MeshDesk-macos-arm64.dmg) | C/S 原生磁盘镜像，内含 `MeshDesk.app` 与拖入「应用程序」快捷入口 |
| **Linux 中继单文件（推荐）** | [`docker-compose.yml`](https://github.com/adamhebrew/meshdesk/releases/latest/download/docker-compose.yml) | 单文件自包含 Compose（内嵌纯 `iroh-relay` 与 Caddy 443 隐蔽反代） |
| **Linux 中继部署包（`x86_64`）** | [`meshdesk-relay-deploy.tar.gz`](https://github.com/adamhebrew/meshdesk/releases/latest/download/meshdesk-relay-deploy.tar.gz) | 完整中继部署配置包（`Dockerfile`、`Caddyfile`、`entrypoint.sh`、`docker-compose.yml`、`meshdesk-relay.service`） |
| **校验清单** | [`SHA256SUMS.txt`](https://github.com/adamhebrew/meshdesk/releases/latest/download/SHA256SUMS.txt) | 所有发布产物的 SHA-256 校验值（Release 同步签发 GitHub SLSA Provenance） |

### 2. 三步完成互联

1. **部署 Linux 纯中继**：拉取 `docker-compose.yml`，配置 `.env` 后执行 `docker compose up -d --build`，并用 `meshdesk --check-relay --relay-url https://<你的域名>` 验证 WebSocket `/relay` 握手连通（详见 [`docs/RELAY_DEPLOYMENT.md`](docs/RELAY_DEPLOYMENT.md)）。
2. **安装原生客户端**：运行 Windows `.exe` 安装向导或将 macOS `.dmg` 中的 `MeshDesk.app` 拖入 `Applications`。
3. **填入中继并连接**：在设备 A、B 的「网络与安全」页填入 `<RELAY_URL>` 保存；复制设备 A 的固定 `Endpoint ID`，在设备 B 粘贴并点击「连接远端桌面」。

> **macOS 首次打开提示「无法验证开发者」或「已损坏」**，在终端执行一次解除隔离即可：
> ```bash
> xattr -dr com.apple.quarantine /Applications/MeshDesk.app
> ```

## 核心特性与安全边界

- **P2P 优先与全链路端到端加密**：局域网 mDNS 自动发现与 QUIC 打洞直连（`DIRECT`），受限网络自动回退自建 443 TLS 中继（`RELAY`），中继无法解密任何画面、音频、文件或键鼠输入。
- **硬件加速与低延迟热路径管线**：macOS VideoToolbox 与 Windows Media Foundation 硬件 H.264 编解码（支持 `auto`/`hw`/`sw` 配置与 OpenH264 自动回退）、单遍 LUT 色彩转换（`I420/NV12 → RGBA8`）、全局 3 帧 RGBA 缓冲池与零分配局部 GPU 纹理更新（`set_partial`）、输入驱动瞬时采图唤醒（`<5ms`）以及闭环 `StreamFeedback` 自适应码率（ABR）。
- **单窗口多标签协同体验**：原生多标签文件传输（拖放上传、`.meshdesk.part` 断点续传与 CRC32 校验）、端到端双向会话聊天、动态视口与被控端分辨率一键匹配/还原、以及桌面端交互式呼入连接逐项授权审批窗（30 秒 fail-closed）与被控悬浮聊天/一键断开面板。
- **跨平台无缝键鼠与系统服务**：USB HID 物理扫描码 + IME 文本直传与失焦防卡键（`ReleaseAll`）、Windows ↔ macOS 智能 `Cmd ↔ Ctrl` 互换；Windows `LocalSystem` 服务支持开机未登录、锁屏输入密码、UAC 与一键 `Ctrl+Alt+Del` (SAS)。
- **三层零信任安全加固**：
  1. **系统密钥库托管**：节点私钥与默认自动生成的 80-bit 高熵访问口令优先存入 macOS Keychain / Windows DPAPI（`meshdesk.toml` 仅写 `__KEYSTORE__` 哨兵），Linux/无头环境回退 `0600` 文件。
  2. **有界防爆破与路径边界**：`AccessGate` 在 `accept()` 入口校验白名单，单节点 60 秒内 5 次口令错误锁定 5 分钟（追踪表硬上限 4096 条）；文件传输严格拦截路径穿越与符号链接越界。
  3. **最小暴露面中继**：通过 `.env` 的 `RELAY_ALLOWLIST` 静态收敛合法节点，仅开放 TCP 80/443 WebSocket `/relay`。

## 文档导航

| 文档 | 内容 |
| :--- | :--- |
| [`docs/USAGE.md`](docs/USAGE.md) | 桌面端运行模式、开机自启、远控快捷键、独立文件传输、完整命令行参数表、资源硬限制与排查指南 |
| [`docs/RELAY_DEPLOYMENT.md`](docs/RELAY_DEPLOYMENT.md) | Linux 443 隐蔽中继单文件部署、`.env` 配置、`--check-relay` 自检与容器资源限制 |
| [`meshdesk.toml.example`](meshdesk.toml.example) | 统一配置文件模板（含全部配置项默认值与合法范围） |
| [`GLOSSARY.md`](GLOSSARY.md) | 项目统一领域词汇表 |
| [`docs/DOCS_POLICY.md`](docs/DOCS_POLICY.md) | 代码变更与文档同步门禁规范（Tier 1 契约测试 / Tier 2 路径门禁） |
| [`docs/adr/0001-remote-client-seam.md`](docs/adr/0001-remote-client-seam.md) | ADR-0001：远端客户端操作级接缝设计 |
| [`docs/adr/0002-desktop-console-deep-modules.md`](docs/adr/0002-desktop-console-deep-modules.md) | ADR-0002：桌面控制台无头深模块解耦 |

## 开发与发布

```bash
# 本地门禁、单测与严格 Clippy（需要 Rust Edition 2024）
./scripts/check_module_limits.sh
python3 -m unittest discover -s deploy/relay -v
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

推送版本标签（如 `git push origin v1.3.0`）或在 GitHub Actions 手动触发 `Build & Release` 工作流，即可自动完成 Windows（`x86_64` / `ARM64`）、macOS（`arm64`）与 Linux 中继产物的构建、SLSA 溯源签发与发布。

## 开源协议

本项目采用 `MIT OR Apache-2.0` 双重许可协议，可按需任选其一。
