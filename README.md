# drift

基于 `iroh`（QUIC + NAT 穿透）与自建 Linux `iroh-relay` 的**自托管、低延迟跨平台远程桌面工具**。  
除 Linux 中继容器外，**macOS（Apple Silicon）直接提供 `.dmg` 安装镜像**、**Windows（`x86_64`）直接提供 `.exe` 图形化安装程序**——安装后的同一个应用可同时作为**被控端**与**主控端**运行。

- **优先点对点直连**：打洞成功后视频、音频与键鼠控制直接走 `DIRECT` P2P QUIC，**不消耗中继 VPS 带宽**；仅在严苛防火墙或双对称 NAT 下自动回退至自建 443 TLS 中继（`RELAY`）。
- **低延迟媒体管线**：每帧独立 QUIC 单向流（无队头阻塞）、有界新鲜度帧槽位（丢弃过期帧不堆积延迟）、桌面锐度优化 H.264、ABR 自适应码率/帧率，以及独立 QUIC 通道实时音频回传（IMA ADPCM + 150ms 有界缓冲）。
- **双端一体 + 内置 Web 配置台**：同一固定 `Endpoint ID` 支持边控远端边被连入、内置本地浏览器配置台（`127.0.0.1:17600`，零外部依赖，所有配置前端可视化修改并热重载）、多显示器热键切换、双向剪贴板、独立 QUIC 通道高速文件传输（CRC32 校验）、会话访问口令、无损一键截图、实时观控切换，以及应用内置的 Windows/macOS 后台开机自启管理。

---

## 目录

- [架构与流量路径](#架构与流量路径)
- [发布产物（v0.1.0）](#发布产物v010)
- [三分钟快速上手](#三分钟快速上手)
- [一、Linux 中继服务器部署](#一linux-中继服务器部署)
- [二、端侧运行模式（Windows / Apple Silicon macOS）](#二端侧运行模式windows--apple-silicon-macos)
- [三、快捷键、文件传输与参数参考](#三快捷键文件传输与参数参考)
- [四、Windows / macOS 后台开机自启](#四windows--macos-后台开机自启应用内置)
- [五、三层安全加固（强烈建议）](#五三层安全加固强烈建议)
- [六、常见问题排查](#六常见问题排查)
- [项目结构与云端编译](#项目结构与云端编译)

---

## 架构与流量路径

```mermaid
flowchart LR
    A["设备 A (Windows / macOS arm64)<br/>统一桌面应用 Drift (Host + Client)"]
    B["设备 B (Windows / macOS arm64)<br/>统一桌面应用 Drift (Host + Client)"]
    R["Linux 中继容器 (drift-relay)<br/>TCP 443 TLS + UDP 7842"]

    A <-->|"1. 握手协调 / 极端网络兜底 (RELAY)"| R
    B <-->|"1. 握手协调 / 极端网络兜底 (RELAY)"| R
    A <==>|"2. 打洞成功后 P2P 直连 (DIRECT)<br/>视频 / 音频 / 键鼠 / 文件"| B
```

| 通道 ALPN | 作用 | 特性 |
| :--- | :--- | :--- |
| `/drift/v1` | 控制信令、键鼠输入、剪贴板、H.264 视频帧 | 控制走双向流，每帧视频走独立单向流，无队头阻塞 |
| `/drift/audio/v1` | 实时桌面音频回传 | 独立连接与单向流，每 20ms 一包 IMA ADPCM，与画面彻底隔离 |
| `/drift/file/v1` | 共享目录文件上传/下载/列表 | 独立连接，64 KiB 流式分块 + 端到端 CRC32 校验，不阻塞桌面帧 |

---

## 发布产物（`v0.1.0`）

直接前往仓库 **Releases** 页面下载对应平台的安装包或部署包，无需本机安装 Rust 环境：

| 平台 / 用途 | 文件名 | 说明 |
| :--- | :--- | :--- |
| **Windows（`x86_64`）** | `Drift-Setup-windows-x86_64.exe` | 标准向导式安装程序（含开始菜单/桌面快捷方式与卸载程序），安装后为双端一体桌面应用 |
| **macOS Apple Silicon（M 系列）** | `Drift-macos-arm64.dmg` | 标准磁盘镜像，内含 `Drift.app` 与拖入「应用程序」快捷入口，双端一体桌面应用 |
| **Linux 中继容器部署包（`x86_64`）** | `drift-relay-deploy.tar.gz` | 含 `Dockerfile`、`docker-compose.yml`、`.env.example`、`entrypoint.sh` |
| **校验清单** | `SHA256SUMS.txt` | 所有发布产物的 SHA-256 校验值 |

---

## 三分钟快速上手

1. **部署 Linux 中继**：在 VPS 解压 `drift-relay-deploy.tar.gz`，配置 `.env` 后执行 `docker compose up -d --build`，通过 `docker compose logs drift-relay` 获取发布的 `<RELAY_URL>`。
2. **安装并打开桌面应用**：
   - **Windows**：双击 `Drift-Setup-windows-x86_64.exe` 完成安装，从桌面或开始菜单打开 **Drift**，自动弹出本地 Web 配置台（`127.0.0.1:17600`，无黑框控制台）。
   - **macOS（Apple Silicon）**：打开 `Drift-macos-arm64.dmg`，将 `Drift.app` 拖入 `Applications`，打开 **Drift** 自动进入本地 Web 配置台。
3. **填好中继并一键互联**：在设备 A、B 的 Web 配置台中填入 `<RELAY_URL>` 并保存，复制设备 A 的固定 `Endpoint ID`，在设备 B 的「快捷连接」中粘贴并点击连接，即可发起低延迟远控（同时两台设备可互相连入）。

> **macOS 首次打开提示「无法验证开发者」或「已损坏」时**（未购 Apple 商业签名证书的正常系统拦截），在终端执行一次解除隔离即可：
> ```bash
> xattr -dr com.apple.quarantine /Applications/Drift.app
> ```

---

## 一、Linux 中继服务器部署

中继仅负责节点握手协调与打洞失败时的加密转发，**全程端到端 TLS 加密，中继无法解密任何画面、音频、文件或输入数据**。

### 1. 放行防火墙端口
- **TLS 生产模式（推荐）**：域名解析至 VPS 公网 IP，放行 **TCP 80**（Let's Encrypt 证书签发）、**TCP 443**（HTTPS 中继）、**UDP 7842**（QUIC 地址发现）。
- **无域名联调模式**：放行 **TCP 3340**。

### 2. 构建并启动容器
```bash
tar -xzf drift-relay-deploy.tar.gz
cd drift-relay-deploy
cp .env.example .env
```

按场景编辑 `.env`：
- **TLS 生产模式**：`RELAY_MODE=tls`、`RELAY_DOMAIN=<你的域名>`、`RELAY_EMAIL=<你的邮箱>`
- **无域名联调模式**：`RELAY_MODE=dev`、`RELAY_PUBLIC_IP=<VPS公网IP>`

一键构建并后台启动：
```bash
docker compose up -d --build
```

### 3. 获取应发布给端侧的连接信息
```bash
docker compose logs drift-relay
```
容器启动时会自动打印可直接分发给 Windows / macOS 端侧的 `relay_url`、`drift.toml` 配置段与命令行示例。

---

## 二、端侧运行模式（Windows / Apple Silicon macOS）

安装后的 **Drift** 桌面应用会根据启动方式、参数与配置自动切换模式（Windows 采用原生无黑框 GUI 子系统；若应用已在后台运行，再次双击桌面图标会自动唤起已有的 Web 配置台而不会重复启动实例）：

| 运行模式 | 触发方式 | 行为说明 |
| :--- | :--- | :--- |
| **被控守护 + Web 配置台（默认双击启动）** | 双击桌面应用或直接运行 | 开启本机被控服务并在 `127.0.0.1:17600` 启动本地 Web 配置台（自动打开浏览器），可可视化配置所有参数并一键连接远端 |
| **静默被控守护** | 显式传 `--host-only`（开机自启默认模式） | 后台运行被控服务与本地 Web 配置台，但**不自动弹出浏览器**，随时可手动访问 `127.0.0.1:17600` 修改配置 |
| **被控 + 主控一体** | 传 `--peer-id` / `--ticket`，或在 `drift.toml` 填好 `[client].peer_id` | 在同一 `Endpoint ID` 上同时开启本机被控服务与远控窗口（标题栏显示 `[HOST+CLIENT]`） |
| **纯主控** | 连接命令附加 `--no-host`（或 `drift.toml` 设 `[host].enabled = false`） | 仅打开远控窗口连接远端，不对外暴露本机服务 |

### 应用数据目录（安装版自动适配）
为兼容只读安装目录（如 `/Applications/Drift.app` 与 `C:\Program Files\Drift`），配置文件、私钥、共享文件与截图默认保存在系统标准用户数据目录：
- **macOS**：`~/Library/Application Support/Drift/`（`drift.toml`、`drift.key`、`drift-shared/`、`screenshots/`）
- **Windows**：`%APPDATA%\Drift\`（`drift.toml`、`drift.key`、`drift-shared\`、`screenshots\`）

> 若当前工作目录已手工放置 `./drift.toml`，仍会自动优先加载以便便携调试。

### 内置前端配置台（零依赖、全项可配）
打开 **Drift**（无需手写 `drift.toml`）即可自动打开本地 Web 配置台（仅监听回环地址 `127.0.0.1:17600`，拒绝外部与跨源访问）：
- **概览与快捷连接**：一键复制本机 `Endpoint ID` / `Ticket`，输入远端目标直接拉起独立远控桌面窗口、实时探测 `DIRECT` / `RELAY` 打洞延迟、浏览远端共享目录文件。
- **全配置可视化管理**：覆盖公共网络（`relay_url`、`key_path`、`access_token` 及随机强口令生成）、被控服务（双向互控、键鼠控制、文件传输与共享目录、剪贴板、音频、实测本机显示器下拉选择、码率滑块、白名单标签管理）与主控画面（默认目标、编码宽度、帧率、码率、显示器、仅观看、重连等）。
- **持久化与热重载**：点击「保存配置」（或 `Ctrl/Cmd + S`）自动写入标准数据目录中的 `drift.toml`，被控端运行参数**立即热生效**；并支持在页面内一键开启/卸载系统开机后台自启。

---

## 三、快捷键、文件传输与参数参考

### 1. 远控窗口内置快捷键
所有快捷键均以 **右 Ctrl** 为前缀，避免与远端系统快捷键冲突：

| 快捷键 | 功能 |
| :--- | :--- |
| `右 Ctrl + 1 / 2 / 3 / 4` | 实时切换远端第 1–4 块显示器 |
| `右 Ctrl + S` | 无损保存当前远控画面到应用数据目录 `screenshots/drift-shot-<时间戳>.bmp` |
| `右 Ctrl + V` | 实时切换“操控模式 / 仅观看模式（`[VIEW]`）”，切入仅观看时自动释放已按键鼠防卡键 |
| `右 Ctrl + M` | 实时切换远控音频“静音（`[MUTE]`）/ 恢复播放” |
| `右 Ctrl + R` | 立即向远端请求关键帧（IDR）刷新画面 |
| `右 Ctrl + Esc` | 关闭主控窗口并退出 |

窗口标题栏每秒刷新状态示例：  
`drift (1280x720) [HOST+CLIENT] | DIRECT | mon#0/2 | rtt=8.4ms | fps=30 | drop=0`

### 2. 独立 QUIC 高速文件传输
所有上传与下载均严格限制在远端 `--transfer-dir`（默认位于应用数据目录下的 `drift-shared`）内，内置路径穿越防护与临时文件原子落盘。可在 Web 配置台直接浏览远端文件，也可通过安装后的命令行调用（macOS 为 `/Applications/Drift.app/Contents/MacOS/drift`，Windows 为 `C:\Program Files\Drift\drift.exe`）：

```bash
# 查看远端共享目录文件列表
/Applications/Drift.app/Contents/MacOS/drift --list-remote-files

# 上传本地文件到远端共享目录（可选 --remote-name 重命名）
/Applications/Drift.app/Contents/MacOS/drift --send-file ./report.zip

# 从远端共享目录下载文件到本地（可选 --out 指定本地保存路径）
/Applications/Drift.app/Contents/MacOS/drift --pull-file report.zip --out ./downloaded-report.zip
```
> 若尚未在 Web 配置台保存 `drift.toml`，在上述命令中追加 `--relay-url <RELAY_URL> --peer-id <REMOTE_ENDPOINT_ID>`（及可选 `--access-token <口令>`）即可。

### 3. 常用命令行参数速查

| 参数 | 适用角色 | 说明 |
| :--- | :--- | :--- |
| `--config <路径>` | 通用 | 指定配置文件（默认自动读写标准应用数据目录下的 `drift.toml`） |
| `--ui-port <端口>` | 通用 | 本地 Web 配置台监听端口（仅 `127.0.0.1`，默认 `17600`，环境变量 `DRIFT_UI_PORT`） |
| `--no-ui` / `--no-browser` | 通用 | 禁用内置 Web 配置台 / 启动配置台时不自动打开浏览器 |
| `--relay-url <URL>` | 通用 | 自建中继地址（环境变量 `DRIFT_RELAY_URL`） |
| `--key-path <路径>` | 通用 | 持久化私钥路径（默认应用数据目录 `drift.key`，环境变量 `DRIFT_KEY_PATH`） |
| `--access-token <口令>` | 通用 | 会话访问口令（环境变量 `DRIFT_ACCESS_TOKEN`） |
| `--install-autostart` / `--uninstall-autostart` / `--autostart-status` | 通用 | 内置安装、卸载或查询本机开机后台自启状态 |
| `--list-monitors` | 通用 | 列出本机所有显示器编号与分辨率后退出 |
| `--allow-peer <ID>` | 被控 | 允许连入的远端 `Endpoint ID` 白名单（可重复传入） |
| `--transfer-dir <目录>` | 被控 | 文件传输共享目录（默认应用数据目录 `drift-shared`） |
| `--no-input` / `--no-file-transfer` | 被控 | 禁用远端键鼠注入 / 禁用文件传输服务 |
| `--no-clipboard` / `--no-audio` | 通用 | 禁用双向剪贴板 / 禁用实时音频 |
| `--max-width <像素>` / `--fps <帧率>` | 主控 | 最大编码宽度（默认 `1280`，`0` 为原生）/ 目标帧率（默认 `30`） |
| `--bitrate-kbps <码率>` / `--monitor <编号>` | 主控 | 直连码率上限（默认 `4000`）/ 初始显示器编号（默认 `0`） |
| `--view-only` / `--no-reconnect` | 主控 | 启动即仅观看 / 关闭断线自动重连 |
| `--ping-only` / `--interactive` | 诊断 | 纯网络连通性与打洞延迟探测 / 交互式文本回显测试 |

---

## 四、Windows / macOS 后台开机自启（应用内置）

无需任何外部脚本，**Drift** 已内置跨平台后台自启管理（采用交互式图形会话级守护以支持采图与键鼠注入，后台自动以 `--host-only` 静默运行并在异常退出时自动拉起）。

- **推荐方式**：直接在本地 Web 配置台（`127.0.0.1:17600`）点击「开启后台开机自启 / 卸载自启」按钮即可控制。
- **命令行方式**（如需自动化脚本调用）：
  - **Windows**（管理员 PowerShell）：`& "C:\Program Files\Drift\drift.exe" --install-autostart` / `--autostart-status` / `--uninstall-autostart`
  - **macOS**（用户级 LaunchAgent）：`/Applications/Drift.app/Contents/MacOS/drift --install-autostart` / `--autostart-status` / `--uninstall-autostart`（日志位于 `~/Library/Logs/drift/`）

---

## 五、三层安全加固（强烈建议）

首次在各端运行并获取固定 `Endpoint ID` 后，建议完成以下三层锁定：

1. **中继层白名单**：在 Linux VPS 的 `.env` 中设置 `RELAY_ALLOWLIST=<ID1>,<ID2>,<ID3>`，执行 `docker compose up -d --force-recreate`，防止第三方蹭用中继带宽。
2. **节点层白名单**：在被控端 Web 配置台或 `drift.toml` 的 `[host].allow_peers` 中填入允许接入的远端 `Endpoint ID`。
3. **会话访问口令**：在各端 Web 配置台或 `drift.toml` 顶层配置相同的 `access_token`，实现节点身份 + 访问口令双重校验。

---

## 六、常见问题排查

| 现象 | 原因与解决方法 |
| :--- | :--- |
| 标题栏一直显示 `RELAY` 未升级 `DIRECT` | 至少一端处于严格对称 NAT 或公司防火墙屏蔽了出站 UDP；此时自动走 443 TLS 中继兜底，ABR 会自动控流维持低延迟 |
| macOS 首次打开提示「无法验证开发者 / 已损坏」 | 终端执行 `xattr -dr com.apple.quarantine /Applications/Drift.app` 后重新打开 |
| macOS 作为被控端黑屏或无法操控键鼠 | 在 **系统设置 → 隐私与安全性** 中为 **Drift** 开启 **屏幕录制** 与 **辅助功能** 权限 |
| macOS 作为被控端无系统声音回传 | Windows 默认通过 WASAPI Loopback 零配置采集系统音；macOS 采集默认输入设备，如需回传系统音请安装 BlackHole 等虚拟音频设备并设为默认输入 |
| Windows 被控端无法点击管理员弹窗（UAC） | 以管理员身份运行 **Drift**，或在第四节中以管理员权限启用内置后台开机自启（已配置最高权限） |

---

## 项目结构与云端编译

```text
.
├── crates/
│   ├── drift/              # 统一桌面主程序（被控后台服务 + 主控桌面/音频/文件 + 内置 Web 配置台 + 内置自启）
│   ├── drift-proto/        # 协议定义（视频/音频/文件帧、CRC32、访问口令校验）
│   ├── drift-transport/    # iroh QUIC 传输封装、私钥持久化、标准应用数据目录与 drift.toml 读写
│   └── drift-media/        # 屏幕采集、OpenH264、ABR、IMA ADPCM 音频、键鼠注入、剪贴板
├── packaging/
│   ├── generate_icons.py   # 零依赖生成 macOS .icns 与 Windows .ico 应用图标
│   ├── macos/Info.plist    # macOS Drift.app 应用包元数据与权限声明
│   └── windows/drift.iss   # Windows Inno Setup 6 图形化安装程序脚本
├── deploy/
│   └── relay/              # Linux 中继容器 Dockerfile、docker-compose.yml 与启动脚本
├── drift.toml.example      # 统一配置文件模板
└── .github/workflows/
    └── release.yml         # GitHub Actions 自动编译打包（Windows .exe 安装包 + macOS .dmg + Linux 中继容器）
```

推送版本标签（如 `git push -f origin v0.1.0`）或在 GitHub Actions 页面手动触发 `Build & Release` 即可自动完成全平台云端构建并生成 Release 产物。
