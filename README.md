# MeshDesk

基于 `iroh`（QUIC + NAT 穿透）与自建 Linux `iroh-relay` 的**自托管、低延迟跨平台远程桌面工具**。

`v0.1.8` · `Rust Edition 2024` · `MIT OR Apache-2.0` · `Windows x86_64 / ARM64` · `macOS arm64` · `Linux Relay`

采用**端侧纯原生 C/S + 中继 B/S 管理**架构：
- **原生桌面端（C/S，无浏览器 / 无本地 Web 服务）**：同一原生应用集成本机被控服务与主控控制台，提供 macOS（Apple Silicon）`.dmg` 镜像与 Windows（`x86_64` / `ARM64`）`.exe` 向导式安装程序。
- **Linux 中继服务器（B/S 管理台）**：单文件 `docker-compose.yml` 一键部署 `iroh-relay` 与内置中文 Web 管理台（默认 `:8080`），支持状态监控、配置片段一键复制、白名单与限流热重载及实时日志查看。

## 目录

- [核心特性](#核心特性)
- [架构概览](#架构概览)
- [快速开始](#快速开始)
- [部署与安装](#部署与安装)
  - [Linux 中继服务器（B/S）](#linux-中继服务器bs)
  - [Windows / macOS 原生客户端（C/S）](#windows--macos-原生客户端cs)
  - [内置后台开机自启](#内置后台开机自启)
- [使用指南](#使用指南)
  - [远控窗口快捷键](#远控窗口快捷键)
  - [独立 QUIC 文件传输](#独立-quic-文件传输)
  - [配置文件与命令行参数](#配置文件与命令行参数)
- [安全与资源治理](#安全与资源治理)
  - [三层安全加固](#三层安全加固)
  - [资源占用硬限制](#资源占用硬限制)
- [常见问题排查](#常见问题排查)
- [开发与构建](#开发与构建)
  - [项目结构](#项目结构)
  - [本地测试与静态检查](#本地测试与静态检查)
  - [云端编译与发布](#云端编译与发布)
- [开源协议](#开源协议)

## 核心特性

- **P2P 优先、局域网 mDNS 与加密中继兜底**：支持局域网 mDNS 自动发现与 QUIC keepalive 保活，默认优先打洞直连（`DIRECT`），受限网络自动回退自建 TLS 中继（`RELAY`）并提供结构化断连诊断；全程端到端加密，中继无法解密任何画面、音频、文件或键鼠输入。
- **防卡死视频管线与多通道 ALPN 隔离**：控制/视频、桌面音频、文件传输运行在独立通道；高优先级信令与高频鼠标输入隔离，内置首帧/关键帧看门狗、采集器异常自重建与高延迟音频自动静音保护。
- **跨平台无缝键鼠与桌面体验**：支持 USB HID 物理扫描码优先输入协议（V2 自动协商，Windows 直走 `SendInput(KEYEVENTF_SCANCODE)`、macOS 直走 `kVK_*` 绕过中文输入法与布局漂移，并兼容旧版被控端）、Windows ↔ macOS 双向智能键位映射（`Cmd ↔ Ctrl` 自动互换，可随时切直通）、失焦/快捷键防卡键回收、自适应与原始 1:1 视口缩放、多显示器实时切换、自适应码率（ABR）、双向剪贴板、无损截图、仅观看模式与内置开机后台自启。
- **严格的安全与资源边界**：内置中继/节点双层白名单、常量时间访问口令校验、RAII 并发许可、共享目录与截图配额治理以及 CPU/内存/磁盘硬限制。

## 架构概览

```mermaid
flowchart LR
    A["设备 A (Windows / macOS arm64)<br/>原生 C/S 桌面应用 MeshDesk (Host + Client)"]
    B["设备 B (Windows / macOS arm64)<br/>原生 C/S 桌面应用 MeshDesk (Host + Client)"]
    R["Linux 中继容器 (meshdesk-relay)<br/>TCP 443 TLS + UDP 7842<br/>内置 B/S 管理台 (:8080)"]
    W["运维浏览器 (B/S)<br/>白名单 / 限流 / 实时日志"]

    W <-->|"管理口令登录 :8080"| R
    A <-->|"1. 握手协调 / 极端网络兜底 (RELAY)"| R
    B <-->|"1. 握手协调 / 极端网络兜底 (RELAY)"| R
    A <==>|"2. 打洞成功后 P2P 直连 (DIRECT)<br/>视频 / 音频 / 键鼠 / 文件"| B
```

| 通道 ALPN | 作用 | 特性 |
| :--- | :--- | :--- |
| `/meshdesk/v1` | 控制信令、键鼠输入、剪贴板、H.264 视频帧 | 控制走双向流，每帧视频走独立单向流，无队头阻塞 |
| `/meshdesk/audio/v1` | 实时桌面音频回传 | 独立连接与单向流，每 20ms 一包 IMA ADPCM，与画面彻底隔离 |
| `/meshdesk/file/v1` | 共享目录文件/目录上传、下载与递归列表 | 独立连接，64 KiB 流式分块 + `.meshdesk.part` 断点续传 + 视频 RTT 感知节流 + 端到端 CRC32 校验 |

> 核心领域术语、架构决策与文档同步规范见 [`GLOSSARY.md`](GLOSSARY.md)、[`docs/adr/0001-remote-client-seam.md`](docs/adr/0001-remote-client-seam.md)、[`docs/adr/0002-desktop-console-deep-modules.md`](docs/adr/0002-desktop-console-deep-modules.md) 与 [`docs/DOCS_POLICY.md`](docs/DOCS_POLICY.md)。

## 快速开始

### 1. 下载最新稳定版产物（当前 `v0.1.8`）

- **最新 Release 总览页**：[https://github.com/adamhebrew/meshdesk/releases/latest](https://github.com/adamhebrew/meshdesk/releases/latest)
- **云端构建进度**：[https://github.com/adamhebrew/meshdesk/actions/workflows/release.yml](https://github.com/adamhebrew/meshdesk/actions/workflows/release.yml)

| 平台 / 用途 | 文件名与直链（自动指向最新版） | 说明 |
| :--- | :--- | :--- |
| **Windows（`x86_64`）** | [`MeshDesk-Setup-windows-x86_64.exe`](https://github.com/adamhebrew/meshdesk/releases/latest/download/MeshDesk-Setup-windows-x86_64.exe) | C/S 原生桌面安装程序（含快捷方式与卸载程序），双端一体 |
| **Windows（`ARM64`）** | [`MeshDesk-Setup-windows-arm64.exe`](https://github.com/adamhebrew/meshdesk/releases/latest/download/MeshDesk-Setup-windows-arm64.exe) | C/S 原生桌面安装程序（Windows on ARM 原生编译），双端一体 |
| **macOS Apple Silicon** | [`MeshDesk-macos-arm64.dmg`](https://github.com/adamhebrew/meshdesk/releases/latest/download/MeshDesk-macos-arm64.dmg) | C/S 原生磁盘镜像，内含 `MeshDesk.app` 与拖入「应用程序」快捷入口 |
| **Linux 中继单文件（推荐）** | [`docker-compose.yml`](https://github.com/adamhebrew/meshdesk/releases/latest/download/docker-compose.yml) | 单文件自包含 Compose（内嵌 Dockerfile 与 B/S 中文管理台） |
| **Linux 中继部署包（`x86_64`）** | [`meshdesk-relay-deploy.tar.gz`](https://github.com/adamhebrew/meshdesk/releases/latest/download/meshdesk-relay-deploy.tar.gz) | 完整源码部署包（含 `Dockerfile`、`docker-compose.yml`、`admin_server.py` 与 `admin_ui/`） |
| **校验清单** | [`SHA256SUMS.txt`](https://github.com/adamhebrew/meshdesk/releases/latest/download/SHA256SUMS.txt) | 所有发布产物的 SHA-256 校验值 |


### 2. 三步完成互联

1. **部署 Linux 中继**：在服务器拉取 `docker-compose.yml`，配置 `.env` 后执行 `docker compose up -d --build`，通过 `docker compose logs meshdesk-relay` 获取 `<RELAY_URL>` 与 B/S 管理台口令。
2. **安装原生客户端**：
   - **Windows**：按架构运行 `MeshDesk-Setup-windows-x86_64.exe` 或 `MeshDesk-Setup-windows-arm64.exe`，从桌面或开始菜单启动 **MeshDesk**。
   - **macOS（Apple Silicon）**：打开 `MeshDesk-macos-arm64.dmg`，将 `MeshDesk.app` 拖入 `Applications` 后启动。
3. **填入中继并连接**：在设备 A、B 的「网络与安全」页填入 `<RELAY_URL>` 保存并重启；复制设备 A 的固定 `Endpoint ID`，在设备 B 的「概览与快捷连接」页粘贴并点击「连接远端桌面」。

> **macOS 首次打开提示「无法验证开发者」或「已损坏」**（未购 Apple 商业签名证书的正常系统拦截），在终端执行一次解除隔离即可：
> ```bash
> xattr -dr com.apple.quarantine /Applications/MeshDesk.app
> ```

## 部署与安装

### Linux 中继服务器（B/S）

#### 防火墙端口
- **TLS 生产模式（推荐）**：域名解析至 VPS 公网 IP，放行 **TCP 80**（Let's Encrypt 签发）、**TCP 443**（HTTPS 中继）、**UDP 7842**（QUIC 地址发现）、**TCP 8080**（B/S 管理台，可通过 `RELAY_ADMIN_PORT` 修改或仅限内网/白名单访问）。
- **无域名联调模式**：放行 **TCP 3340** 与 **TCP 8080**。

#### 单文件拉取并启动（推荐）
`docker-compose.yml` 已通过 `dockerfile_inline` 内嵌完整多阶段构建与 B/S 中文管理台（要求 Docker Compose v2.17+）：

```bash
mkdir -p meshdesk-relay && cd meshdesk-relay
curl -fLO https://github.com/adamhebrew/meshdesk/releases/latest/download/docker-compose.yml
```

在同目录创建 `.env`：

```bash
# 场景 1：TLS 生产模式（推荐，自动签发 443 证书）
cat > .env << 'ENVEOF'
RELAY_MODE=tls
RELAY_DOMAIN=relay.example.com
RELAY_EMAIL=admin@example.com
RELAY_ADMIN_ENABLE=true
RELAY_ADMIN_PORT=8080
RELAY_ADMIN_TOKEN=
ENVEOF

# 场景 2：无域名快速联调（用公网 IP:3340）
# RELAY_MODE=dev
# RELAY_PUBLIC_IP=<VPS公网IP>
```

构建并后台启动：

```bash
docker compose up -d --build
docker compose logs -f meshdesk-relay
```

> 如需自行定制中继脚本，可下载 `meshdesk-relay-deploy.tar.gz` 解压修改后再构建。

#### B/S 浏览器管理台能力
访问 `<域名或IP>:8080` 并使用 `RELAY_ADMIN_TOKEN` 登录后支持：
- **概览与发布信息**：查看 `iroh-relay` 状态、PID 与运行时长，一键复制 `relay_url` 与 `meshdesk.toml` 配置片段。
- **白名单与限流热重载**：可视化增删 `Endpoint ID` 白名单、调整单节点限速与突发带宽、开关 UDP 7842，保存后自动重写 `/app/relay.toml` 并平滑重载中继进程。
- **实时日志与配置预览**：浏览最近 300 行 `iroh-relay` 日志（支持关键字筛选）与当前 `relay.toml`。

### Windows / macOS 原生客户端（C/S）

端侧采用纯 Rust 原生 GUI（`eframe/egui` 控制台 + `winit + softbuffer` 统一物理像素远控视口），自动加载系统原生中文字体（macOS `PingFang` / Windows `Microsoft YaHei`），支持深浅色主题切换。

| 运行模式 | 触发方式 | 行为说明 |
| :--- | :--- | :--- |
| **原生控制台 + 本机被控（默认）** | 双击应用或无参数运行 | 同进程运行本机被控服务并打开原生控制台，支持复制 `Endpoint ID`、可视化修改配置（保存即热重载）、探测 NAT 延迟、浏览远端文件与一键发起远控 |
| **静默无界面被控守护** | 传入 `--host-only` | 纯后台静默运行本机被控服务，不打开窗口（开机自启默认模式） |
| **直接远控窗口（双端一体）** | 传入 `--peer-id` / `--ticket`，或配置 `[client].peer_id` | 直接打开远控窗口，默认同时开启本机被控服务（加 `--no-host` 仅作主控） |

#### 标准应用数据目录
为兼容只读安装目录（`/Applications/MeshDesk.app` 与 `C:\Program Files\MeshDesk`），配置文件、私钥、共享文件与截图默认存放在系统标准用户数据目录：
- **macOS**：`~/Library/Application Support/MeshDesk/`（`meshdesk.toml`、`meshdesk.key`、`meshdesk-shared/`、`screenshots/`）
- **Windows**：`%APPDATA%\MeshDesk\`（`meshdesk.toml`、`meshdesk.key`、`meshdesk-shared\`、`screenshots\`）

> 若当前工作目录存在 `./meshdesk.toml`，仍会自动优先加载以便便携调试。

### 内置后台开机自启

内置跨平台图形会话级自启管理（支持屏幕采集与键鼠注入，以 `--host-only` 静默运行并在异常退出时自动拉起）：
- **图形界面**：在客户端「开机自启与配置」页一键安装或卸载。
- **命令行**：
  - **Windows**（管理员 PowerShell）：`& "C:\Program Files\MeshDesk\meshdesk.exe" --install-autostart` / `--autostart-status` / `--uninstall-autostart`
  - **macOS**（用户级 LaunchAgent）：`/Applications/MeshDesk.app/Contents/MacOS/meshdesk --install-autostart` / `--autostart-status` / `--uninstall-autostart`（日志位于 `~/Library/Logs/meshdesk/`）

## 使用指南

### 远控窗口快捷键

远控热键修饰前缀按主控端系统自动适配，避免与远端系统快捷键冲突：**macOS 使用 `右 Option`**，**Windows / Linux 使用 `右 Ctrl`**（下表以 `<前缀>` 代指）：

| 快捷键 | 功能 |
| :--- | :--- |
| `<前缀> + 1 / 2 / 3 / 4` | 实时切换远端第 1–4 块显示器 |
| `<前缀> + Z` | 在「自适应（等比居中）」与「原始 1:1（不放大居中）」视口缩放模式间切换 |
| `<前缀> + A` | 切换「窗口自动贴合远端比例（消除黑边）/ 自由比例（`[自由比例]`）」，自适应模式下拖动窗口或跨 DPI 切屏时同步向被控端协商动态编码分辨率 |
| `<前缀> + F` | 在「自动滤镜（降采样/中画幅使用 SWAR 双线性，2× 整数放大走快速路径）」「最近邻」「双线性」缩放滤镜间切换 |
| `<前缀> + D` | 开启/关闭「匹配远端物理分辨率（`[匹配远端分辨率]`，默认关闭）」：支持 Windows / macOS 原生模式热切与切屏/断连/重启三层自动还原，关闭即一键恢复原始分辨率 |
| `<前缀> + P` | 按被控端上报的原生可用分辨率列表（`StreamInfo.available_modes`）逐档轮换远端物理分辨率，末尾自动还原原始分辨率 |
| `<前缀> + S` | 无损保存当前画面至 `screenshots/meshdesk-shot-<时间戳>.bmp` |
| `<前缀> + V` | 切换「操控模式 / 仅观看模式（`[仅观看]`）」，切入仅观看时自动释放已按键鼠 |
| `<前缀> + M` | 切换远控音频「静音（`[静音]`）/ 恢复播放」 |
| `<前缀> + R` | 立即向远端请求关键帧（IDR）刷新画面 |
| `<前缀> + W` | 唤醒被控端屏幕并刷新采集；4 秒内再按一次（或控制通道已阻塞）立即在当前窗口内强制重连 |
| `<前缀> + K` | 在「智能键位（Win ↔ Mac 自动互换 `Ctrl ↔ Cmd`）」与「直通键位」间切换 |
| `<前缀> + Esc` | 关闭主控窗口并退出 |

窗口标题栏每秒刷新实时状态示例：
`MeshDesk · 2560×1440 · P2P直连 19ms · 屏#0/1 · 30fps [Win] [智能键位]  |  右Option: 1-4切屏 Z缩放 A贴合 F滤镜 D分辨率 P切分辨率 S截图 V仅观看 M静音 R关键帧 W唤醒/重连 K键位 Esc退出`

### 独立 QUIC 文件传输

上传与下载均受限于远端 `--transfer-dir`（默认 `meshdesk-shared`），内置安全相对路径校验、路径穿越拦截、配额校验、`.meshdesk.part` 断点续传、递归目录上传与临时文件原子落盘。在活跃远控窗口内可直接**拖入文件或文件夹**自动上传至被控端共享目录，传输过程依据当前视频 RTT 自动节流，避免大文件抢占画面与键鼠带宽。除远控窗口拖入与桌面控制台操作外，也可通过命令行执行：

```bash
# 查看远端共享目录文件列表（含子目录）
/Applications/MeshDesk.app/Contents/MacOS/meshdesk --list-remote-files

# 上传本地文件或整个目录到远端共享目录（可选 --remote-name 重命名，中断后重跑自动断点续传）
/Applications/MeshDesk.app/Contents/MacOS/meshdesk --send-file ./report.zip

# 从远端共享目录下载文件到本地（支持子目录相对路径与断点续传）
/Applications/MeshDesk.app/Contents/MacOS/meshdesk --pull-file report.zip --out ./downloaded-report.zip
```

### 配置文件与命令行参数

完整配置项、默认值与合法边界见 [`meshdesk.toml.example`](meshdesk.toml.example)。命令行参数优先级高于配置文件：

| 参数 | 适用角色 | 说明 |
| :--- | :--- | :--- |
| `--config <路径>` | 通用 | 指定配置文件路径（默认读取应用数据目录下 `meshdesk.toml`） |
| `--host-only` / `--no-host` | 通用 | 仅静默后台被控（无窗口）/ 仅作主控端 |
| `--relay-url <URL>` | 通用 | 自建中继地址（环境变量 `MESHDESK_RELAY_URL`） |
| `--key-path <路径>` | 通用 | 持久化私钥路径（环境变量 `MESHDESK_KEY_PATH`） |
| `--access-token <口令>` | 通用 | 会话访问口令（环境变量 `MESHDESK_ACCESS_TOKEN`） |
| `--enable-n0-discovery` | 通用 | 指定自建中继时仍同时启用 n0 公共发现服务 |
| `--install-autostart` / `--uninstall-autostart` / `--autostart-status` | 通用 | 安装、卸载或查询开机后台自启状态 |
| `--uninstall-all` | 通用 | 一键彻底卸载并清理本机服务、配置、私钥、共享文件与日志 |
| `--list-monitors` | 通用 | 列出本机显示器编号与分辨率后退出 |
| `--allow-peer <ID>` | 被控 | 允许连入的远端 `Endpoint ID` 白名单（可重复传入） |
| `--transfer-dir <目录>` | 被控 | 文件传输共享目录（默认 `meshdesk-shared`） |
| `--no-input` / `--no-file-transfer` | 被控 | 禁用远端键鼠注入 / 禁用文件传输服务 |
| `--no-clipboard` / `--no-audio` | 通用 | 禁用双向剪贴板 / 禁用实时音频 |
| `--max-width <像素>` / `--fps <帧率>` | 主控 | 最大编码宽度（默认 `1280`，`0` 为原生）/ 目标帧率（`5..=60`，默认 `30`） |
| `--bitrate-kbps <码率>` / `--monitor <编号>` | 主控 | 直连码率上限（默认 `4000`）/ 初始显示器编号（默认 `0`） |
| `--view-only` / `--no-reconnect` | 主控 | 启动即仅观看 / 关闭断线自动重连 |
| `--ping-only` / `--count <次数>` / `--interval-ms <毫秒>` | 诊断 | 网络连通性与打洞延迟探测（可配置探测次数与间隔） |
| `--interactive` | 诊断 | 交互式文本回显测试 |

## 安全与资源治理

### 三层安全加固

首次在各端获取固定 `Endpoint ID` 后，建议完成三层锁定：
1. **中继层白名单（B/S 管理台）**：将各端 `Endpoint ID` 加入中继白名单并热重载，防止第三方蹭用带宽。
2. **节点层白名单（C/S 被控端）**：在「本机被控服务」页配置允许连入的远端 `Endpoint ID`。
3. **会话访问口令与进程隔离**：在各端配置相同的 `access_token`，由被控端 `AccessGate` 统一执行常量时间校验、功能开关与 RAII 并发许可控制；桌面端拉起独立远控窗口时通过 `stdin` JSON 管道传递会话规格，避免在进程命令行（`argv`）中暴露访问口令。

### 资源占用硬限制

| 维度 | 桌面端（Windows / macOS 原生 C/S） | Linux 中继（Docker / systemd） |
| :--- | :--- | :--- |
| **CPU** | 异步线程池 `1–2` worker + 最多 `4` 阻塞线程；OpenH264 编码 `≤2` 线程；静态画面跳过编码，静止 >1 秒降频至 ~6.6 Hz；主控按目标 FPS 节流；单路并发视频 + 最多 2 路并发上传 | `cpus: 1.0`（systemd `CPUQuota=100%`）；`TOKIO_WORKER_THREADS=2`；B/S 管理台并发 HTTP 线程硬限 `8`（超载返回 503） |
| **内存** | 线程栈 `1 MiB`；I420/RGBA 缓冲区零分配复用并自动 `shrink_to`；音频采集零每帧堆分配且队列上限 ~80 ms；协议帧上限收紧（视频 `4 MiB` / 控制 `512 KiB` / 音频 `8 KiB`） | `mem_limit: 256m`（禁 swap，systemd `MemoryMax=256M`）；`pids_limit: 128`；日志内存环上限 `200` 行 × `512` 字符；白名单上限 `256` 条 |
| **磁盘** | Release 开启 `panic=abort` + LTO + strip；共享目录默认单文件 `≤256 MiB`、总额 `≤1024 MiB`；截图目录默认 `≤100 MiB`（超限淘汰旧图）；启动自动清理 >1 小时残留 `.meshdesk.part` 并截断超 `5 MiB` 日志 | Docker `json-file` 日志轮转上限 `10m × 3`（最多 `30 MB`）；`/tmp` 限制 `32 MB` tmpfs；`strip` 精简中继二进制并禁用 `.pyc` 写入 |

## 常见问题排查

| 现象 | 原因与解决方法 |
| :--- | :--- |
| 标题栏一直显示 `RELAY` 未升级 `DIRECT` | 至少一端处于严格对称 NAT 或防火墙屏蔽出站 UDP；此时自动走 443 TLS 中继兜底，ABR 自动控流维持低延迟 |
| macOS 首次打开提示「无法验证开发者 / 已损坏」 | 终端执行 `xattr -dr com.apple.quarantine /Applications/MeshDesk.app` 后重新打开 |
| macOS 被控端黑屏或无法操控键鼠 | 在 **系统设置 → 隐私与安全性** 为 **MeshDesk** 开启 **屏幕录制** 与 **辅助功能** 权限 |
| macOS 被控端无系统声音回传 | Windows 默认通过 WASAPI Loopback 采集系统音；macOS 采集默认输入设备，可安装 BlackHole 等虚拟音频设备并设为默认输入 |
| Windows 被控端无法点击管理员弹窗（UAC） | 以管理员身份运行 **MeshDesk**，或以管理员权限启用内置开机自启（已配置最高权限） |
| Windows 被控端锁屏后显示 `[已锁屏/安全桌面]` | 用户态进程受 Windows UIPI / Winlogon 安全桌面隔离限制，无法直接操控锁屏界面输入密码；活跃远控期间会自动阻止系统息屏/休眠，若被控端已手动锁屏，本地解锁后远控窗口会在 3 秒内自动恢复画面与键鼠（也可按 `<前缀> + W` 立即唤醒/重连） |

## 开发与构建

### 项目结构

```text
.
├── crates/
│   ├── meshdesk/                  # 纯原生 C/S 桌面主程序（eframe/egui 控制台 + winit/softbuffer 远控窗口 + 内置自启）
│   │   └── src/
│   │       ├── console_state.rs   # 桌面控制台状态与配置热重载深模块
│   │       ├── console_tasks.rs   # 异步任务编排器（连接、探测、文件列表与自启状态）
│   │       ├── connect_diag.rs    # 结构化连接阶段耗时与故障分类诊断
│   │       ├── remote_client.rs   # 远端文件传输与连通性探测深模块（文件名清洗、进度回调、超时）
│   │       ├── runtime_config.rs  # 统一配置优先级解析、边界裁剪与 --session-stdin 会话规格
│   │       └── host_service/      # 被控端目录模块：access_gate（鉴权/并发闸门）、video_pipeline（采编管线）、mod（协议路由）
│   ├── meshdesk-proto/            # 协议定义（视频/音频/文件帧、PlatformOs、CRC32、访问口令校验）
│   ├── meshdesk-transport/        # iroh QUIC 传输封装、mDNS 局域网发现、私钥持久化、meshdesk.toml 读写与 storage 治理
│   └── meshdesk-media/            # 屏幕采集、OpenH264、ABR、IMA ADPCM 音频、跨平台键鼠映射与注入、剪贴板
├── docs/
│   ├── DOCS_POLICY.md             # 代码变更与文档同步强制规范（Tier 1/2 门禁与豁免规则）
│   └── adr/                       # 架构决策记录（0001-remote-client-seam.md、0002-desktop-console-deep-modules.md）
├── GLOSSARY.md                    # 项目统一领域词汇表
├── packaging/
│   ├── generate_icons.py          # 零依赖生成 macOS .icns 与 Windows .ico 应用图标
│   ├── macos/Info.plist           # macOS MeshDesk.app 元数据与权限声明
│   └── windows/meshdesk.iss       # Windows Inno Setup 6 安装程序脚本
├── deploy/
│   └── relay/                     # Linux 中继容器（Dockerfile、docker-compose.yml、admin_server.py、admin_ui/）
├── meshdesk.toml.example          # 统一配置文件模板
└── .github/workflows/
    ├── ci.yml                     # 三平台（Linux/macOS/Windows）测试、严格 Clippy、中继校验与 actionlint
    ├── docs-check.yml             # PR 级 Tier-2 代码-文档同步门禁（Docs Sync Gate）
    └── release.yml                # GitHub Actions 全平台自动构建与 Release 发布
```

### 本地测试与静态检查

需要 Rust 工具链（`edition = "2024"`）：

```bash
cargo test --workspace
cargo clippy --workspace --all-targets
```

### 云端编译与发布

推送版本标签（如 `git push origin v0.1.8`）或在 GitHub Actions 页面手动触发 `Build & Release` 工作流，即可自动完成 Windows（`x86_64` / `ARM64`）、macOS（`arm64`）与 Linux 中继产物的构建与发布。

## 开源协议

本项目采用 `MIT OR Apache-2.0` 双重许可协议，可按需任选其一。
