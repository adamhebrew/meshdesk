# drift 用户手册

`drift` 是基于 `iroh`（QUIC + NAT 穿透）与自建 Linux `iroh-relay` 的自研低延迟远程桌面工具。

- **流量路径**：打洞成功后视频流与键鼠控制直接走点对点 QUIC（`DIRECT`），**不消耗中继 VPS 带宽**；仅在公司防火墙封禁 UDP 或双对称 NAT 下自动回退至自建 443 TLS 中继（`RELAY`）。
- **核心特性**：每帧独立 QUIC 单向流（无队头阻塞）、有界新鲜度帧队列（丢弃过期帧不堆积延迟）、桌面锐度优化 H.264、ABR 自适应码率/帧率、独立 QUIC 通道实时音频采集与回传（IMA ADPCM + 静音热键）、多显示器热键切换、双向剪贴板同步、独立 QUIC 通道高速文件传输（CRC32 校验）、会话访问口令认证、本地一键截图与实时观控切换、`drift.toml` 免参数配置、断线自动重连，以及 Windows/macOS 后台自启脚本。

---

## 目标平台与发布产物（`v0.1.0`）

GitHub Releases 中提供以下独立下载项（均无需本地编译）：

| 角色 | 支持平台 | 下载文件 / 镜像 |
| :--- | :--- | :--- |
| **中继服务器** | Linux（`x86_64`） | `drift-relay-deploy.tar.gz`（含 `Dockerfile`、`docker-compose.yml`、`.env.example`、`entrypoint.sh`） |
| **被控端（Host）** | Windows（`x86_64`） | `drift-host-windows-x86_64.exe` |
| **被控端（Host）** | macOS Apple Silicon（M 系列） | `drift-host-macos-arm64` |
| **主控端（Client）** | Windows（`x86_64`） | `drift-client-windows-x86_64.exe` |
| **主控端（Client）** | macOS Apple Silicon（M 系列） | `drift-client-macos-arm64` |
| **后台自启脚本包** | Windows & macOS Apple Silicon | `drift-service-scripts.tar.gz`（含计划任务脚本、`LaunchAgent` 脚本与 `drift.toml.example`） |

---

## 一、Linux 中继服务器部署（`drift-relay`）

中继仅负责节点握手协调与打洞失败时的加密转发，不解密任何画面或输入数据。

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

### 3. 查看中继应发布给主/被控端的连接信息
运行下面命令，容器会自动打印可直接分发给被控端与主控端的 `relay_url`、`drift.toml` 配置段与命令行启动示例：

```bash
docker compose logs drift-relay
```

---

## 二、被控端使用方法（Windows / `drift-host`）

### 1. 首次启动获取节点 ID 与 Ticket
在被控端 Windows PowerShell 中运行（把 `<RELAY_URL>` 替换为上一步中继日志输出的发布地址）：

```powershell
.\drift-host-windows-x86_64.exe --relay-url <RELAY_URL>
```

首次运行会在同目录生成持久化私钥 `host.key`（切勿泄露），并打印固定不变的 **`Endpoint ID`** 和本次的 **`Ticket`**。

### 2. 多显示器查看与常用参数

```powershell
# 查看所有显示器编号与分辨率
.\drift-host-windows-x86_64.exe --list-monitors

# 指定显示器、码率上限，并仅允许指定主控端接入
.\drift-host-windows-x86_64.exe `
  --relay-url <RELAY_URL> `
  --monitor 0 `
  --bitrate-kbps 6000 `
  --allow-peer <CLIENT_ENDPOINT_ID>
```

常用开关：
- `--allow-peer <ID>`：客户端白名单（可重复传多个），拒绝未授权节点连接；
- `--access-token <口令>`（或环境变量 `DRIFT_ACCESS_TOKEN`）：启用会话访问口令，主控端必须提供相同口令才能查看桌面或传输文件；
- `--transfer-dir <目录>`（默认 `./drift-shared`）：指定文件传输共享目录，所有上传与下载均严格限制在该目录内；
- `--no-file-transfer`：禁用独立文件传输服务；
- `--no-input`：只读观看模式，禁止远端控制键鼠；
- `--no-clipboard`：关闭双向剪贴板同步；
- `--no-audio`：关闭实时音频采集与回传（Windows 默认通过 WASAPI Loopback 零配置采集系统声音；macOS 采集默认输入设备，如需采集系统声音可将 BlackHole 等虚拟音频设备设为默认输入）；
- `--config <路径>`：指定配置文件（不传时自动加载同目录 `drift.toml`）。

### 3. 使用 `drift.toml` 免参数启动（推荐）
将 `drift.toml.example` 复制为同目录的 `drift.toml`，填写 `[host]` 段的 `relay_url` 与 `allow_peers` 后，直接双击或执行 `.\drift-host-windows-x86_64.exe` 即可启动。

---

## 三、主控端使用方法（Windows / Apple Silicon macOS / `drift-client`）

### 1. 首次运行准备（仅 macOS Apple Silicon）
M 系列 Mac 下载 `drift-client-macos-arm64` 后，首次运行前在终端执行一次：

```bash
chmod +x ./drift-client-macos-arm64
xattr -d com.apple.quarantine ./drift-client-macos-arm64
```

### 2. 启动远控桌面窗口
- **首次联调（使用被控端打印的 Ticket）**：
  ```bash
  # macOS (Apple Silicon)
  ./drift-client-macos-arm64 --relay-url <RELAY_URL> --ticket <HOST_TICKET>

  # Windows PowerShell
  .\drift-client-windows-x86_64.exe --relay-url <RELAY_URL> --ticket <HOST_TICKET>
  ```
- **日常使用（使用被控端固定 Endpoint ID）**：
  ```bash
  ./drift-client-macos-arm64 --relay-url <RELAY_URL> --peer-id <HOST_ENDPOINT_ID>
  ```
- **免参数启动（推荐）**：将 `drift.toml.example` 复制为同目录 `drift.toml`，填好 `[client]` 段的 `relay_url` 与 `peer_id`，之后直接运行程序即可自动连入并打开桌面窗口。

### 3. 主控端常用参数
- `--access-token <口令>`（或环境变量 `DRIFT_ACCESS_TOKEN`）：当被控端启用访问口令时传入；
- `--max-width <像素>`：最大编码宽度（默认 `1280`，传 `0` 使用被控端原生分辨率）；
- `--fps <帧率>`：目标帧率（默认 `30`，范围 `5..=60`）；
- `--bitrate-kbps <码率>`：直连码率上限（默认 `4000` kbps，中继模式下会自动限流保护 VPS 带宽）；
- `--monitor <编号>`：初始连接的被控端显示器编号（默认 `0`）；
- `--view-only`：仅观看，不发送键鼠事件（运行中可按 `右 Ctrl + V` 随时切换）；
- `--no-clipboard`：关闭双向剪贴板同步；
- `--no-audio`：关闭远控实时音频播放（运行中可按 `右 Ctrl + M` 随时静音/取消静音）；
- `--no-reconnect`：关闭断线自动重连（默认开启，Wi-Fi 波动或休眠唤醒会自动重连）。

### 4. 窗口标题栏与快捷键
窗口标题栏每秒刷新实时状态：
`drift (1280x720) | DIRECT | mon#0/2 | rtt=8.4ms | fps=30 | drop=0`
- `DIRECT`：已打洞直连，流量不经 VPS；`RELAY`：当前走自建中继兜底；`[VIEW]`：当前处于仅观看模式；`[MUTE]`：远控音频已静音。

内置快捷键（均以**右 Ctrl** 为前缀，避免与远端系统快捷键冲突）：
- **`右 Ctrl + 1 / 2 / 3 / 4`**：实时切换被控端第 1–4 块显示器；
- **`右 Ctrl + S`**：将当前远控画面无损截图保存至本地（`drift-shot-<时间戳>.bmp`）；
- **`右 Ctrl + V`**：实时切换“操控模式 / 仅观看模式（VIEW-ONLY）”，切入仅观看时自动释放已按下的键鼠防止卡键；
- **`右 Ctrl + M`**：实时切换远控音频“静音 / 恢复播放”；
- **`右 Ctrl + R`**：立即向被控端请求一个关键帧（IDR）刷新画面；
- **`右 Ctrl + Esc`**：关闭主控端窗口并退出。

### 5. 独立 QUIC 高速文件传输（不阻塞桌面画面）
文件传输运行在独立 ALPN（`/drift/file/v1`）上，走同一套打洞/中继链路与白名单/口令鉴权，支持 64 KiB 流式分块与端到端 CRC32 校验：

```bash
# 查看被控端共享目录（默认 drift-shared）中的所有文件
./drift-client-macos-arm64 --list-remote-files

# 上传本地文件到被控端共享目录（可选 --remote-name 重命名）
./drift-client-macos-arm64 --send-file ./report.zip

# 从被控端共享目录下载文件到本地（可选 --out 指定保存路径）
./drift-client-macos-arm64 --pull-file report.zip --out ./downloaded-report.zip
```

> 若未配置 `drift.toml`，在上述命令中补充 `--relay-url <RELAY_URL> --peer-id <HOST_ENDPOINT_ID>`（以及可选 `--access-token <口令>`）即可。

### 6. 纯网络与打洞诊断模式（不打开画面窗口）

```bash
# 周期探测路径（DIRECT/RELAY）与延迟
./drift-client-macos-arm64 --relay-url <RELAY_URL> --peer-id <HOST_ENDPOINT_ID> --ping-only --count 10

# 交互式文本回显测试
./drift-client-macos-arm64 --relay-url <RELAY_URL> --peer-id <HOST_ENDPOINT_ID> --interactive
```

---

## 四、Windows / macOS 被控端后台开机自启

> 远程桌面采图与键鼠注入必须运行在交互式图形桌面会话中（Windows Session 0 服务与 macOS root Daemon 均会被系统隔离），因此使用下方提供的会话级后台自启脚本（位于仓库 `deploy/service/` 或 Release 中的 `drift-service-scripts.tar.gz`）。

### 1. Windows 被控端（任务计划程序高权限静默自启）
先在可执行文件同目录准备好 `drift.toml`，然后以**管理员身份**打开 PowerShell 运行：

```powershell
# 安装并立即后台启动（无黑框窗口，崩溃自动拉起，支持点击 UAC 窗口）
Set-ExecutionPolicy -Scope Process Bypass
.\deploy\service\windows\install-host-service.ps1 `
  -ExePath "C:\drift\drift-host-windows-x86_64.exe" `
  -WorkDir "C:\drift"

# 卸载后台自启任务
.\deploy\service\windows\uninstall-host-service.ps1
```

日志自动写入 `<WorkDir>\logs\drift-host.log`。

### 2. macOS Apple Silicon 被控端（用户级 LaunchAgent）
先在可执行文件同目录准备好 `drift.toml`，在终端运行：

```bash
chmod +x ./deploy/service/macos/*.sh

# 安装并立即启动（登录后自动拉起，异常退出自动重启）
./deploy/service/macos/install-host-launchagent.sh /path/to/drift-host-macos-arm64

# 卸载后台自启
./deploy/service/macos/uninstall-host-launchagent.sh
```

日志位于 `~/Library/Logs/drift/drift-host.out.log` 与 `drift-host.err.log`。

---

## 五、上线安全加固（强烈建议）

首次在两端各运行一次并拿到固定 `Endpoint ID` 后，建议执行三层安全锁定：
1. **锁定 Linux 中继白名单**：在 VPS 的 `.env` 里设置 `RELAY_ALLOWLIST=<HOST_ID>,<CLIENT1_ID>,<CLIENT2_ID>`，然后执行 `docker compose up -d --force-recreate`，防止第三方蹭用你的 VPS 中继带宽。
2. **锁定被控端白名单**：在被控端 `drift.toml` 的 `[host].allow_peers` 中填入允许接入的主控端 `Endpoint ID`。
3. **启用会话访问口令**：在被控端与主控端的 `drift.toml` 中配置相同的 `access_token`（或启动时传 `--access-token`），实现节点身份 + 访问口令双重校验。

---

## 六、常见问题排查

- **窗口标题一直显示 `RELAY` 未升级 `DIRECT`**：说明至少一端处于严格对称 NAT 或公司防火墙完全屏蔽了出站 UDP；此时会自动走 443 TLS 中继保底，ABR 会自动控制码率以维持低延迟。
- **macOS 作为被控端时无法采集画面或注入键鼠**：需在 **系统设置 → 隐私与安全性** 中为终端/可执行文件开启 **屏幕录制** 与 **辅助功能** 权限。
- **Windows 被控端画面无法点击管理员权限窗口（UAC）**：以管理员身份运行 `drift-host-windows-x86_64.exe` 即可向提权窗口注入键鼠事件。
