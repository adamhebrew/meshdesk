# drift 用户手册

`drift` 是基于 `iroh`（QUIC + NAT 穿透）与自建 Linux `iroh-relay` 的自研低延迟远程桌面工具。**Windows 与 Apple Silicon macOS 均为单一可执行文件，同一个应用可同时作为被控端与主控端运行。**

- **流量路径**：打洞成功后视频流、音频流与键鼠控制直接走点对点 QUIC（`DIRECT`），**不消耗中继 VPS 带宽**；仅在公司防火墙封禁 UDP 或双对称 NAT 下自动回退至自建 443 TLS 中继（`RELAY`）。
- **核心特性**：单程序双端一体（同一 `Endpoint ID` 可边控远端边被连入）、每帧独立 QUIC 单向流（无队头阻塞）、有界新鲜度帧队列、桌面锐度优化 H.264、ABR 自适应码率/帧率、独立 QUIC 通道实时音频采集与回传（IMA ADPCM + 静音热键）、多显示器热键切换、双向剪贴板同步、独立 QUIC 通道高速文件传输（CRC32 校验）、会话访问口令认证、本地一键截图与实时观控切换、`drift.toml` 免参数配置、断线自动重连，以及 Windows/macOS 后台自启脚本。

---

## 目标平台与发布产物（`v0.1.0`）

GitHub Releases 中提供以下独立下载项（均无需本地编译）：

| 角色 | 支持平台 | 下载文件 / 镜像 |
| :--- | :--- | :--- |
| **中继服务器** | Linux（`x86_64`） | `drift-relay-deploy.tar.gz`（含 `Dockerfile`、`docker-compose.yml`、`.env.example`、`entrypoint.sh`） |
| **统一客户端（主控 + 被控一体）** | Windows（`x86_64`） | `drift-windows-x86_64.exe` |
| **统一客户端（主控 + 被控一体）** | macOS Apple Silicon（M 系列） | `drift-macos-arm64` |
| **后台自启脚本包** | Windows & macOS Apple Silicon | `drift-service-scripts.tar.gz`（含计划任务脚本、`LaunchAgent` 脚本与 `drift.toml.example`） |

---

## 一、Linux 中继服务器部署（`drift-relay`）

中继仅负责节点握手协调与打洞失败时的加密转发，不解密任何画面、音频、文件或输入数据。

### 1. 准备端口
- **生产 TLS 模式（推荐）**：将域名解析到 Linux VPS 公网 IP，放行 **TCP 80**（Let's Encrypt 证书校验）、**TCP 443**（HTTPS 中继）、**UDP 7842**（QUIC 地址发现）。
- **无域名联调模式**：放行 **TCP 3340**。

### 2. 一键构建并启动容器
将仓库中的 `deploy/relay/` 目录（或解压 `drift-relay-deploy.tar.gz`）上传到 Linux 服务器：

```bash
cd drift-relay-deploy   # 或 cd deploy/relay
cp .env.example .env
```

编辑 `.env`：
- **TLS 生产模式**：填 `RELAY_MODE=tls`、`RELAY_DOMAIN=<你的域名>`、`RELAY_EMAIL=<你的邮箱>`
- **无域名联调模式**：填 `RELAY_MODE=dev`、`RELAY_PUBLIC_IP=<你的VPS公网IP>`

启动构建并运行：

```bash
docker compose up -d --build
```

### 3. 查看中继发布信息
运行下面命令，容器会自动打印可直接分发给各端的 `relay_url`、`drift.toml` 配置与命令行启动示例：

```bash
docker compose logs drift-relay
```

---

## 二、端侧运行模式（Windows / Apple Silicon macOS 统一程序 `drift`）

> **macOS Apple Silicon 首次运行前**在终端执行一次：
> ```bash
> chmod +x ./drift-macos-arm64
> xattr -d com.apple.quarantine ./drift-macos-arm64
> ```

首次运行会在同目录生成持久化私钥 `drift.key`（切勿泄露），决定本机固定不变的唯一 **`Endpoint ID`**。同一个程序支持三种运行模式：

### 模式 A：纯被控守护模式（等待他人连入）
不传 `--peer-id` / `--ticket` 且 `drift.toml` 未填 `client.peer_id`，或显式传 `--host-only` 时自动进入：

```powershell
# Windows PowerShell
.\drift-windows-x86_64.exe --relay-url <RELAY_URL>

# 若 drift.toml 中填了 peer_id 但本次只想静默做被控端：
.\drift-windows-x86_64.exe --host-only
```

```bash
# macOS (Apple Silicon)
./drift-macos-arm64 --relay-url <RELAY_URL>
```

启动后会打印本机固定 **`Endpoint ID`** 和 **`Ticket`**，并同时开启桌面推流、实时音频回传与共享目录文件服务。

### 模式 B：被控 + 主控同时运行模式（默认联机模式）
只要传入远端 `--peer-id` 或 `--ticket`（或在 `drift.toml` 的 `[client].peer_id` 中填写），`drift` 会**在同一个 `Endpoint ID` 上同时启动本机被控服务并打开远控桌面窗口**（窗口标题栏显示 `[HOST+CLIENT]`），实现多机随时双向互控：

```bash
# macOS 连接远端（同时本机也可被他人连入）
./drift-macos-arm64 --relay-url <RELAY_URL> --peer-id <REMOTE_ENDPOINT_ID>

# Windows 连接远端（首次联调也可使用 --ticket <REMOTE_TICKET>）
.\drift-windows-x86_64.exe --relay-url <RELAY_URL> --ticket <REMOTE_TICKET>
```

### 模式 C：纯主控模式（不对外共享本机）
在连接命令后加 `--no-host`（或在 `drift.toml` 的 `[host]` 中设 `enabled = false`），则本次运行仅连接远端，不对外暴露本机桌面、音频和文件：

```bash
./drift-macos-arm64 --relay-url <RELAY_URL> --peer-id <REMOTE_ENDPOINT_ID> --no-host
```

### 免参数启动（推荐）
将 `drift.toml.example` 复制为同目录的 `drift.toml`，在顶层填好 `relay_url`（及可选 `access_token`）：
- 留空 `[client].peer_id`：直接运行程序即以**纯被控端**启动；
- 填好 `[client].peer_id`：直接运行程序即以**被控 + 主控双端模式**启动并打开远控窗口。

---

## 三、常用参数、快捷键与功能指南

### 1. 常用命令行参数
- **公共 / 安全**：
  - `--config <路径>`：指定配置文件（不传时自动加载同目录 `drift.toml`）；
  - `--access-token <口令>`（或环境变量 `DRIFT_ACCESS_TOKEN`）：启用会话访问口令（本机被控校验与连接远端共用）；
  - `--allow-peer <ID>`：本机被控端客户端白名单（可重复传多个）；
  - `--list-monitors`：列出本机所有显示器编号与分辨率后退出。
- **被控端控制**：
  - `--transfer-dir <目录>`（默认 `./drift-shared`）：文件传输共享目录，所有上传/下载严格限制在该目录内；
  - `--no-file-transfer`：禁用本机文件传输服务；
  - `--no-input`：本机仅允许观看，禁止远端注入键鼠；
  - `--no-clipboard` / `--no-audio`：禁用剪贴板同步或实时音频（Windows 默认通过 WASAPI Loopback 零配置采集系统声音；macOS 采集默认输入设备，如需采集系统声音可将 BlackHole 等虚拟音频设备设为默认输入）。
- **主控端画面与体验**：
  - `--max-width <像素>`：最大编码宽度（默认 `1280`，传 `0` 使用远端原生分辨率）；
  - `--fps <帧率>`：目标帧率（默认 `30`，范围 `5..=60`）；
  - `--bitrate-kbps <码率>`：直连码率上限（默认 `4000` kbps，中继模式下自动限流保护 VPS 带宽）；
  - `--monitor <编号>`：目标显示器编号（默认 `0`）；
  - `--view-only`：仅观看，不发送键鼠事件（运行中可按 `右 Ctrl + V` 随时切换）；
  - `--no-reconnect`：关闭断线自动重连（默认开启）。

### 2. 窗口标题栏与快捷键
窗口标题栏每秒刷新实时状态：
`drift (1280x720) [HOST+CLIENT] | DIRECT | mon#0/2 | rtt=8.4ms | fps=30 | drop=0`
- `[HOST+CLIENT]`：本机被控服务同步在线；`DIRECT`：已打洞直连不经 VPS；`RELAY`：自建中继兜底；`[VIEW]`：仅观看模式；`[MUTE]`：音频已静音。

内置快捷键（均以**右 Ctrl** 为前缀，避免与远端系统快捷键冲突）：
- **`右 Ctrl + 1 / 2 / 3 / 4`**：实时切换远端第 1–4 块显示器；
- **`右 Ctrl + S`**：将当前远控画面无损截图保存至本地（`drift-shot-<时间戳>.bmp`）；
- **`右 Ctrl + V`**：实时切换“操控模式 / 仅观看模式”，切入仅观看时自动释放已按下的键鼠防止卡键；
- **`右 Ctrl + M`**：实时切换远控音频“静音 / 恢复播放”；
- **`右 Ctrl + R`**：立即向远端请求一个关键帧（IDR）刷新画面；
- **`右 Ctrl + Esc`**：关闭主控窗口并退出。

### 3. 独立 QUIC 高速文件传输（不阻塞桌面画面）
文件传输运行在独立 ALPN（`/drift/file/v1`）上，支持 64 KiB 流式分块与端到端 CRC32 校验：

```bash
# 查看远端共享目录（默认 drift-shared）中的所有文件
./drift-macos-arm64 --list-remote-files

# 上传本地文件到远端共享目录（可选 --remote-name 重命名）
./drift-macos-arm64 --send-file ./report.zip

# 从远端共享目录下载文件到本地（可选 --out 指定保存路径）
./drift-macos-arm64 --pull-file report.zip --out ./downloaded-report.zip
```

> 若未配置 `drift.toml`，在上述命令中补充 `--relay-url <RELAY_URL> --peer-id <REMOTE_ENDPOINT_ID>`（以及可选 `--access-token <口令>`）即可。

### 4. 纯网络与打洞诊断模式

```bash
# 周期探测路径（DIRECT/RELAY）与延迟
./drift-macos-arm64 --relay-url <RELAY_URL> --peer-id <REMOTE_ENDPOINT_ID> --ping-only --count 10

# 交互式文本回显测试
./drift-macos-arm64 --relay-url <RELAY_URL> --peer-id <REMOTE_ENDPOINT_ID> --interactive
```

---

## 四、Windows / macOS 后台开机自启（无人值守被控）

> 远程桌面采图与键鼠注入必须运行在交互式图形桌面会话中（Windows Session 0 服务与 macOS root Daemon 均会被系统隔离），因此使用下方提供的会话级后台自启脚本（位于仓库 `deploy/service/` 或 Release 中的 `drift-service-scripts.tar.gz`），均以 `--host-only` 静默运行。

### 1. Windows（任务计划程序高权限静默自启）
先在可执行文件同目录准备好 `drift.toml`，以**管理员身份**打开 PowerShell 运行：

```powershell
Set-ExecutionPolicy -Scope Process Bypass
.\deploy\service\windows\install-host-service.ps1 `
  -ExePath "C:\drift\drift-windows-x86_64.exe" `
  -WorkDir "C:\drift"

# 卸载后台自启任务
.\deploy\service\windows\uninstall-host-service.ps1
```

日志自动写入 `<WorkDir>\logs\drift-host.log`。

### 2. macOS Apple Silicon（用户级 LaunchAgent）
先在可执行文件同目录准备好 `drift.toml`，在终端运行：

```bash
chmod +x ./deploy/service/macos/*.sh
./deploy/service/macos/install-host-launchagent.sh /path/to/drift-macos-arm64

# 卸载后台自启
./deploy/service/macos/uninstall-host-launchagent.sh
```

日志位于 `~/Library/Logs/drift/drift-host.out.log` 与 `drift-host.err.log`。

---

## 五、上线安全加固（强烈建议）

首次在各端运行一次并拿到各自固定的 `Endpoint ID` 后，建议执行三层安全锁定：
1. **锁定 Linux 中继白名单**：在 VPS 的 `.env` 里设置 `RELAY_ALLOWLIST=<ID1>,<ID2>,<ID3>`，然后执行 `docker compose up -d --force-recreate`，防止第三方蹭用你的 VPS 中继带宽。
2. **锁定本机被控白名单**：在 `drift.toml` 的 `[host].allow_peers` 中填入允许连入本机的远端 `Endpoint ID`。
3. **启用会话访问口令**：在各端 `drift.toml` 顶层配置相同的 `access_token`（或启动时传 `--access-token`），实现节点身份 + 访问口令双重校验。

---

## 六、常见问题排查

- **窗口标题一直显示 `RELAY` 未升级 `DIRECT`**：说明至少一端处于严格对称 NAT 或公司防火墙完全屏蔽了出站 UDP；此时会自动走 443 TLS 中继保底，ABR 会自动控制码率以维持低延迟。
- **macOS 作为被控端时无法采集画面或注入键鼠**：需在 **系统设置 → 隐私与安全性** 中为终端/可执行文件开启 **屏幕录制** 与 **辅助功能** 权限。
- **Windows 被控端画面无法点击管理员权限窗口（UAC）**：以管理员身份运行 `drift-windows-x86_64.exe`（或使用上述后台自启脚本）即可向提权窗口注入键鼠事件。
