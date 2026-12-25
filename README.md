# meshdesk

基于 `iroh`（QUIC + NAT 穿透）与自建 Linux `iroh-relay` 的**自托管、低延迟跨平台远程桌面工具**。  
采用清晰的**端侧纯原生 C/S + 中继 B/S 管理**架构：
- **控制端 & 被控端（纯原生 C/S 桌面应用，无浏览器/无本地 Web 服务）**：**macOS（Apple Silicon）提供 `.dmg` 安装镜像**，**Windows（`x86_64` 与 `ARM64`）均提供 `.exe` 向导式安装程序**；安装后的同一个原生桌面客户端可同时作为**被控端**与**主控端**运行。
- **Linux 中继服务器（B/S Web 管理台）**：一条 `docker compose up -d --build` 即可同时运行 `iroh-relay` 中继与内置 **B/S 浏览器管理控制台（默认 `:8080`）**，支持在线查看状态、复制端侧发布地址、热更新白名单与限流策略、查看实时日志。

---

## 目录

- [架构与流量路径](#架构与流量路径)
- [发布产物（v0.1.0）](#发布产物v010)
- [三分钟快速上手](#三分钟快速上手)
- [一、Linux 中继服务器（B/S 架构）](#一linux-中继服务器bs-架构)
- [二、Windows / macOS 原生客户端（C/S 架构）](#二windows--macos-原生客户端cs-架构)
- [三、快捷键、文件传输与命令行参数](#三快捷键文件传输与命令行参数)
- [四、Windows / macOS 后台开机自启（应用内置）](#四windows--macos-后台开机自启应用内置)
- [五、资源占用硬限制（内存 / CPU / 磁盘）](#五资源占用硬限制内存--cpu--磁盘)
- [六、三层安全加固（强烈建议）](#六三层安全加固强烈建议)
- [七、常见问题排查](#七常见问题排查)
- [项目结构与云端编译](#项目结构与云端编译)

---

## 架构与流量路径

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
| `/meshdesk/file/v1` | 共享目录文件上传/下载/列表 | 独立连接，64 KiB 流式分块 + 端到端 CRC32 校验，不阻塞桌面帧 |

---

## 发布产物与下载地址（`v0.1.0`）

- **Release 总览页**：[https://github.com/adamhebrew/meshdesk/releases/tag/v0.1.0](https://github.com/adamhebrew/meshdesk/releases/tag/v0.1.0)
- **云端构建进度与临时 Artifacts**（手动触发或推送标签后查看）：[https://github.com/adamhebrew/meshdesk/actions/workflows/release.yml](https://github.com/adamhebrew/meshdesk/actions/workflows/release.yml)

| 平台 / 用途 | 文件名与直链下载 | 架构与说明 |
| :--- | :--- | :--- |
| **Windows（`x86_64`）** | [`MeshDesk-Setup-windows-x86_64.exe`](https://github.com/adamhebrew/meshdesk/releases/download/v0.1.0/MeshDesk-Setup-windows-x86_64.exe) | **C/S 原生桌面安装程序**（含开始菜单/桌面快捷方式与卸载程序），双端一体 |
| **Windows（`ARM64`）** | [`MeshDesk-Setup-windows-arm64.exe`](https://github.com/adamhebrew/meshdesk/releases/download/v0.1.0/MeshDesk-Setup-windows-arm64.exe) | **C/S 原生桌面安装程序**（Windows on ARM 原生编译），双端一体 |
| **macOS Apple Silicon（M 系列）** | [`MeshDesk-macos-arm64.dmg`](https://github.com/adamhebrew/meshdesk/releases/download/v0.1.0/MeshDesk-macos-arm64.dmg) | **C/S 原生磁盘镜像**，内含 `MeshDesk.app` 与拖入「应用程序」快捷入口，双端一体 |
| **Linux 中继单文件部署（推荐）** | [`docker-compose.yml`](https://github.com/adamhebrew/meshdesk/releases/download/v0.1.0/docker-compose.yml) | **单文件自包含 Compose**（内嵌 Dockerfile 与 B/S 中文管理台，拉取单文件即可直接 `docker compose up -d --build`） |
| **Linux 中继容器部署包（`x86_64`）** | [`meshdesk-relay-deploy.tar.gz`](https://github.com/adamhebrew/meshdesk/releases/download/v0.1.0/meshdesk-relay-deploy.tar.gz) | **B/S 中继部署包**（含 `Dockerfile`、`docker-compose.yml`、B/S 管理台 `admin_server.py` 与 `admin_ui/`） |
| **校验清单** | [`SHA256SUMS.txt`](https://github.com/adamhebrew/meshdesk/releases/download/v0.1.0/SHA256SUMS.txt) | 所有发布产物的 SHA-256 校验值 |

> **提示**：私有仓库在浏览器直接点击上述直链前请先登录 GitHub 账号；若刚推送 `v0.1.0` 标签，待 Actions 全部绿灯完成（约 5–8 分钟）后产物会自动更新到上述链接。

---

## 三分钟快速上手

1. **部署 Linux 中继（B/S）**：在 Linux 服务器只需拉取单个 `docker-compose.yml`，配置环境变量或 `.env` 后直接执行 `docker compose up -d --build`，通过 `docker compose logs meshdesk-relay` 获取发布的 `<RELAY_URL>` 与 B/S 管理台地址/登录口令。
2. **安装并打开原生客户端（C/S）**：
   - **Windows**：按架构双击 `MeshDesk-Setup-windows-x86_64.exe`（Intel/AMD）或 `MeshDesk-Setup-windows-arm64.exe`（ARM64）完成安装，从桌面或开始菜单打开 **MeshDesk** 原生窗口（无黑框、无浏览器依赖）。
   - **macOS（Apple Silicon）**：打开 `MeshDesk-macos-arm64.dmg`，将 `MeshDesk.app` 拖入 `Applications`，打开 **MeshDesk** 原生窗口。
3. **填好中继并一键互联**：在设备 A、B 的 MeshDesk 桌面端「网络与安全」填入 `<RELAY_URL>` 保存并重启；复制设备 A 的固定 `Endpoint ID`，在设备 B 的「概览与快捷连接」中粘贴并点击「连接远端桌面」即可发起低延迟远控。

> **macOS 首次打开提示「无法验证开发者」或「已损坏」时**（未购 Apple 商业签名证书的正常系统拦截），在终端执行一次解除隔离即可：
> ```bash
> xattr -dr com.apple.quarantine /Applications/MeshDesk.app
> ```

---

## 一、Linux 中继服务器（B/S 架构）

中继仅负责节点握手协调与打洞失败时的加密转发，**全程端到端 TLS 加密，中继无法解密任何画面、音频、文件或输入数据**；内置 B/S Web 管理台提供可视化运维能力。

### 1. 放行防火墙端口
- **TLS 生产模式（推荐）**：域名解析至 VPS 公网 IP，放行 **TCP 80**（Let's Encrypt 证书签发）、**TCP 443**（HTTPS 中继）、**UDP 7842**（QUIC 地址发现）、**TCP 8080**（B/S 管理台，可通过 `RELAY_ADMIN_PORT` 修改或仅限内网/防火墙白名单访问）。
- **无域名联调模式**：放行 **TCP 3340** 与 **TCP 8080**。

### 2. 单文件拉取 `docker-compose.yml` 直接构建并启动（推荐）
`docker-compose.yml` 已通过 `dockerfile_inline` 内嵌完整多阶段构建与 B/S 中文管理台，**无需解压压缩包、无需登录私有仓库**，在 Linux 服务器上直接拉取该单文件即可构建运行（要求 Docker Compose v2.17+）：

```bash
mkdir -p meshdesk-relay && cd meshdesk-relay
# 方式 A：从 Release 直接下载（私有仓库可加 -H "Authorization: token <你的GitHub_PAT>"）
curl -fLO https://github.com/adamhebrew/meshdesk/releases/download/v0.1.0/docker-compose.yml
# 方式 B：或直接将本地/Release 下载的 docker-compose.yml 上传到当前目录
```

按场景在同目录创建 `.env`（或直接修改 `docker-compose.yml` 中的 `environment`）：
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

一键构建镜像并后台启动：
```bash
docker compose up -d --build
docker compose logs -f meshdesk-relay
```

> 如需自行修改中继脚本源码，也可下载完整部署包 `meshdesk-relay-deploy.tar.gz` 解压后修改再构建。

### 3. B/S 浏览器管理台能力
在浏览器打开启动日志中打印的管理台地址（`<你的域名或IP>:8080`），输入 `RELAY_ADMIN_TOKEN` 登录后即可：
- **概览与发布信息**：实时查看 `iroh-relay` 进程状态、PID、运行时长，一键复制 `relay_url` 与 `meshdesk.toml` 配置片段下发给端侧。
- **白名单与限流在线配置**：可视化增删 `Endpoint ID` 白名单、调整单节点限速与突发带宽、开关 UDP 7842 QUIC 地址发现，点击「保存并重载中继」自动写入 `/app/relay.toml` 并平滑重启中继进程（无需重建容器）。
- **实时日志与配置预览**：直接在浏览器查看最近 300 行 `iroh-relay` 实时日志（支持关键字筛选）与当前 `relay.toml` 内容。

---

## 二、Windows / macOS 原生客户端（C/S 架构）

端侧彻底移除浏览器与本地 HTTP 服务，采用纯 Rust 原生桌面 GUI（`eframe/egui` + `minifb` 远控渲染窗口），自动加载系统原生中文字体（macOS `PingFang` / Windows `Microsoft YaHei`），支持深浅色主题切换：

| 运行模式 | 触发方式 | 行为说明 |
| :--- | :--- | :--- |
| **原生桌面控制台 + 本机被控（默认双击启动）** | 双击桌面应用或直接运行 | 在同一进程内运行本机被控服务并打开原生桌面控制台，可复制本机 `Endpoint ID`、可视化修改全部配置（保存即热重载）、探测 NAT 延迟、浏览远端文件并一键拉起远控窗口 |
| **静默无界面被控守护** | 传 `--host-only`（开机自启默认模式） | 纯后台静默运行本机被控服务，不打开任何窗口 |
| **直接远控窗口（被控 + 主控一体）** | 传 `--peer-id` / `--ticket`，或在 `meshdesk.toml` 填好 `[client].peer_id` | 直接打开远控桌面窗口（默认同时开启本机被控服务，加 `--no-host` 仅作主控） |

### 应用数据目录（安装版自动适配）
为兼容只读安装目录（`/Applications/MeshDesk.app` 与 `C:\Program Files\MeshDesk`），配置文件、私钥、共享文件与截图默认保存在系统标准用户数据目录：
- **macOS**：`~/Library/Application Support/MeshDesk/`（`meshdesk.toml`、`meshdesk.key`、`meshdesk-shared/`、`screenshots/`）
- **Windows**：`%APPDATA%\MeshDesk\`（`meshdesk.toml`、`meshdesk.key`、`meshdesk-shared\`、`screenshots\`）

> 若当前工作目录已手工放置 `./meshdesk.toml`，仍会自动优先加载以便便携调试。

---

## 三、快捷键、文件传输与命令行参数

### 1. 远控窗口内置快捷键
所有快捷键均以 **右 Ctrl** 为前缀，避免与远端系统快捷键冲突：

| 快捷键 | 功能 |
| :--- | :--- |
| `右 Ctrl + 1 / 2 / 3 / 4` | 实时切换远端第 1–4 块显示器 |
| `右 Ctrl + S` | 无损保存当前远控画面到应用数据目录 `screenshots/meshdesk-shot-<时间戳>.bmp` |
| `右 Ctrl + V` | 实时切换“操控模式 / 仅观看模式（`[VIEW]`）”，切入仅观看时自动释放已按键鼠防卡键 |
| `右 Ctrl + M` | 实时切换远控音频“静音（`[MUTE]`）/ 恢复播放” |
| `右 Ctrl + R` | 立即向远端请求关键帧（IDR）刷新画面 |
| `右 Ctrl + Esc` | 关闭主控窗口并退出 |

窗口标题栏每秒刷新状态示例：  
`MeshDesk 远控 (1280×720) [双端互控] | 直连 | 屏#0/2 | 延迟 8.4ms | 30帧 | 丢帧:0`

### 2. 独立 QUIC 高速文件传输
所有上传与下载均严格限制在远端 `--transfer-dir`（默认位于应用数据目录下的 `meshdesk-shared`）内，内置路径穿越防护与临时文件原子落盘。可在原生桌面端直接浏览远端文件列表，也可通过命令行上传/下载：

```bash
# 查看远端共享目录文件列表
/Applications/MeshDesk.app/Contents/MacOS/meshdesk --list-remote-files

# 上传本地文件到远端共享目录（可选 --remote-name 重命名）
/Applications/MeshDesk.app/Contents/MacOS/meshdesk --send-file ./report.zip

# 从远端共享目录下载文件到本地（可选 --out 指定本地保存路径）
/Applications/MeshDesk.app/Contents/MacOS/meshdesk --pull-file report.zip --out ./downloaded-report.zip
```

### 3. 常用命令行参数速查

| 参数 | 适用角色 | 说明 |
| :--- | :--- | :--- |
| `--config <路径>` | 通用 | 指定配置文件（默认自动读写标准应用数据目录下的 `meshdesk.toml`） |
| `--host-only` / `--no-host` | 通用 | 仅静默后台被控（无窗口）/ 仅作主控端 |
| `--relay-url <URL>` | 通用 | 自建中继地址（环境变量 `MESHDESK_RELAY_URL`） |
| `--key-path <路径>` | 通用 | 持久化私钥路径（默认应用数据目录 `meshdesk.key`，环境变量 `MESHDESK_KEY_PATH`） |
| `--access-token <口令>` | 通用 | 会话访问口令（环境变量 `MESHDESK_ACCESS_TOKEN`） |
| `--install-autostart` / `--uninstall-autostart` / `--autostart-status` | 通用 | 内置安装、卸载或查询本机开机后台自启状态 |
| `--list-monitors` | 通用 | 列出本机所有显示器编号与分辨率后退出 |
| `--allow-peer <ID>` | 被控 | 允许连入的远端 `Endpoint ID` 白名单（可重复传入） |
| `--transfer-dir <目录>` | 被控 | 文件传输共享目录（默认应用数据目录 `meshdesk-shared`） |
| `--no-input` / `--no-file-transfer` | 被控 | 禁用远端键鼠注入 / 禁用文件传输服务 |
| `--no-clipboard` / `--no-audio` | 通用 | 禁用双向剪贴板 / 禁用实时音频 |
| `--max-width <像素>` / `--fps <帧率>` | 主控 | 最大编码宽度（默认 `1280`，`0` 为原生）/ 目标帧率（默认 `30`） |
| `--bitrate-kbps <码率>` / `--monitor <编号>` | 主控 | 直连码率上限（默认 `4000`）/ 初始显示器编号（默认 `0`） |
| `--view-only` / `--no-reconnect` | 主控 | 启动即仅观看 / 关闭断线自动重连 |
| `--ping-only` / `--interactive` | 诊断 | 纯网络连通性与打洞延迟探测 / 交互式文本回显测试 |

---

## 四、Windows / macOS 后台开机自启（应用内置）

无需任何外部脚本，**MeshDesk** 已内置跨平台后台自启管理（采用交互式图形会话级守护以支持采图与键鼠注入，后台自动以 `--host-only` 静默运行并在异常退出时自动拉起）：

- **推荐方式**：直接在 MeshDesk 原生桌面客户端的「开机自启与配置」页一键开启或卸载。
- **命令行方式**：
  - **Windows**（管理员 PowerShell）：`& "C:\Program Files\MeshDesk\meshdesk.exe" --install-autostart` / `--autostart-status` / `--uninstall-autostart`
  - **macOS**（用户级 LaunchAgent）：`/Applications/MeshDesk.app/Contents/MacOS/meshdesk --install-autostart` / `--autostart-status` / `--uninstall-autostart`（日志位于 `~/Library/Logs/meshdesk/`）

---

## 五、资源占用硬限制（内存 / CPU / 磁盘）

全套程序（桌面端 + Linux 中继容器）内置严格的资源上限，避免长时间驻留后台出现内存泄漏、CPU 空转或磁盘被日志/文件占满：

| 维度 | 桌面端（Windows / macOS 原生 C/S） | Linux 中继（Docker / systemd） |
| :--- | :--- | :--- |
| **CPU 占用** | 异步线程池限制为 `1–2` worker + 最多 `4` 阻塞线程；OpenH264 编码限制 `≤2` 线程；静态画面自动跳过转码与编码，静止 >1 秒降频至 ~6.6 Hz；主控渲染按目标 FPS 节流；单路并发视频会话 + 最多 2 路并发文件会话 | `cpus: 1.0`（systemd `CPUQuota=100%`）；`TOKIO_WORKER_THREADS=2`；B/S 管理台并发 HTTP 线程硬限 `8`（超载返回 503） |
| **内存占用** | 线程栈 `1 MiB`；I420/RGBA 缓冲区零分配复用并在降分辨率后自动 `shrink_to` 归还内存；音频采集零每帧堆分配且队列上限 ~80 ms；协议帧上限收紧（视频 `4 MiB` / 控制 `512 KiB` / 音频 `8 KiB`） | `mem_limit: 256m`（禁 swap，systemd `MemoryMax=256M`）；`pids_limit: 128`；日志内存环上限 `200` 行 × `512` 字符；白名单上限 `256` 条 |
| **磁盘占用** | Release 开启 `panic=abort` + LTO + strip；共享目录默认单文件 `≤256 MiB`、目录总额 `≤1024 MiB`；截图目录默认 `≤100 MiB`（超限自动清理旧图）；启动自动清理 >1 小时残留 `.meshdesk.part` 并将超 `5 MiB` 日志截断至尾部 `256 KiB` | Docker `json-file` 日志轮转上限 `10m × 3`（最多 `30 MB`）；`/tmp` 限制 `32 MB` tmpfs；`strip` 精简中继二进制并禁用 `.pyc` 写入 |

---

## 六、三层安全加固（强烈建议）

首次在各端运行并获取固定 `Endpoint ID` 后，建议完成以下三层锁定：

1. **中继层白名单（B/S 管理台）**：登录中继 B/S 管理台，将各端 `Endpoint ID` 加入白名单并点击「保存并重载中继」，防止第三方蹭用中继带宽。
2. **节点层白名单（C/S 客户端）**：在被控端 MeshDesk 的「本机被控服务」页添加允许连入的远端 `Endpoint ID`。
3. **会话访问口令（C/S 客户端）**：在各端 MeshDesk 的「网络与安全」页配置相同的 `access_token`，实现节点身份 + 访问口令双重校验。

---

## 七、常见问题排查

| 现象 | 原因与解决方法 |
| :--- | :--- |
| 标题栏一直显示 `RELAY` 未升级 `DIRECT` | 至少一端处于严格对称 NAT 或公司防火墙屏蔽了出站 UDP；此时自动走 443 TLS 中继兜底，ABR 会自动控流维持低延迟 |
| macOS 首次打开提示「无法验证开发者 / 已损坏」 | 终端执行 `xattr -dr com.apple.quarantine /Applications/MeshDesk.app` 后重新打开 |
| macOS 作为被控端黑屏或无法操控键鼠 | 在 **系统设置 → 隐私与安全性** 中为 **MeshDesk** 开启 **屏幕录制** 与 **辅助功能** 权限 |
| macOS 作为被控端无系统声音回传 | Windows 默认通过 WASAPI Loopback 零配置采集系统音；macOS 采集默认输入设备，如需回传系统音请安装 BlackHole 等虚拟音频设备并设为默认输入 |
| Windows 被控端无法点击管理员弹窗（UAC） | 以管理员身份运行 **MeshDesk**，或在第四节中以管理员权限启用内置后台开机自启（已配置最高权限） |

---

## 项目结构与云端编译

```text
.
├── crates/
│   ├── meshdesk/              # 纯原生 C/S 桌面主程序（eframe/egui 控制台 + minifb 远控窗口 + 被控服务 + 内置自启）
│   ├── meshdesk-proto/        # 协议定义（视频/音频/文件帧、CRC32、访问口令校验）
│   ├── meshdesk-transport/    # iroh QUIC 传输封装、私钥持久化、标准应用数据目录与 meshdesk.toml 读写
│   └── meshdesk-media/        # 屏幕采集、OpenH264、ABR、IMA ADPCM 音频、键鼠注入、剪贴板
├── packaging/
│   ├── generate_icons.py   # 零依赖生成 macOS .icns 与 Windows .ico 应用图标
│   ├── macos/Info.plist    # macOS MeshDesk.app 应用包元数据与权限声明
│   └── windows/meshdesk.iss   # Windows Inno Setup 6 图形化安装程序脚本
├── deploy/
│   └── relay/              # Linux 中继容器（Dockerfile、docker-compose.yml、B/S 管理后端 admin_server.py 与前端 admin_ui/）
├── meshdesk.toml.example      # 统一配置文件模板
└── .github/workflows/
    └── release.yml         # GitHub Actions 自动编译打包（Windows x86_64/ARM64 .exe 安装包 + macOS .dmg + Linux 中继容器）
```

推送版本标签（如 `git push -f origin v0.1.0`）或在 GitHub Actions 页面手动触发 `Build & Release` 即可自动完成全平台云端构建并生成 Release 产物。
