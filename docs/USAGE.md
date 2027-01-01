# MeshDesk 使用指南与参考手册

本文档为 MeshDesk 桌面端（Windows `x86_64` / `ARM64`、macOS `arm64`）的完整操作与参数参考，与源码契约测试（`doc_contract_tests`）强绑定。

## 运行模式

端侧采用纯 Rust 单窗口原生 GUI（`eframe / glow` 多标签桌面控制台与远控视口），共享唯一 Tokio 运行时与 `iroh::Endpoint`，自动加载系统原生中文字体（macOS `PingFang` / Windows `Microsoft YaHei`），支持深浅色主题切换。

| 运行模式 | 触发方式 | 行为说明 |
| :--- | :--- | :--- |
| **原生控制台 + 本机被控（默认）** | 双击应用或无参数运行 | 同进程运行本机被控服务并打开原生控制台，支持复制 `Endpoint ID`、可视化修改配置（保存即热重载）、探测 NAT 延迟、浏览远端文件与一键发起远控 |
| **静默无界面被控守护** | 传入 `--host-only` | 纯后台静默运行本机被控服务，不打开窗口（开机自启默认模式） |
| **直接远控窗口（双端一体）** | 传入 `--peer-id` / `--ticket`，或配置 `[client].peer_id` | 直接打开远控窗口，默认同时开启本机被控服务（加 `--no-host` 仅作主控） |

## 标准应用数据目录与系统密钥库

为兼容只读安装目录（`/Applications/MeshDesk.app` 与 `C:\Program Files\MeshDesk`），配置、共享文件与截图默认存放在系统标准数据目录：

- **macOS**：`~/Library/Application Support/MeshDesk/`（`meshdesk.toml`、`meshdesk-shared/`、`screenshots/`）；节点私钥与访问口令默认托管于 **macOS Keychain**（`com.meshdesk.remote.keystore`），`meshdesk.toml` 中口令以 `__KEYSTORE__` 哨兵占位。
- **Windows（普通用户态）**：`%APPDATA%\MeshDesk\`；**安装 Windows 系统服务后**自动迁移至 `%ProgramData%\MeshDesk\`（严格 ACL 仅授权 `SYSTEM` 与 `Administrators`）。私钥与访问口令默认经 **Windows DPAPI**（`crypt32.dll`，系统服务模式自动启用 `CRYPTPROTECT_LOCAL_MACHINE`）加密存储，无明文落盘。
- **Linux / 无头 CI 回退**：系统密钥库不可用时自动回退至 `0600` 权限文件。

> 若当前工作目录存在 `./meshdesk.toml`，仍会自动优先加载以便便携调试。

## 内置后台开机自启

- **Windows（`LocalSystem` 系统服务 `MeshDeskService`）**：安装时先创建并锁死 `%ProgramData%\MeshDesk\` ACL（fail-fast，严禁符号链接迁移），启用 `SoftwareSASGeneration` 并通过 Session 0 Broker 在活动控制台会话拉起特权代理；完整支持**开机未登录连接、锁屏界面显示与密码键入、UAC 安全桌面操控以及远控工具栏一键发送 `Ctrl+Alt+Del` (SAS)**。
- **macOS（用户级 `LaunchAgent`）**：登录用户会话内静默运行，支持 `CGSessionCopyCurrentDictionary` + `IsSecureEventInputEnabled` 精准锁屏/密码框状态探测与解锁自动恢复。
- **图形界面**：在客户端「开机自启与配置」页一键安装或卸载（Windows 安装程序亦提供勾选自动注册服务）。
- **命令行**：
  - **Windows**（管理员 PowerShell）：`& "C:\Program Files\MeshDesk\meshdesk.exe" --install-autostart` / `--autostart-status` / `--uninstall-autostart`
  - **macOS**（用户级 LaunchAgent）：`/Applications/MeshDesk.app/Contents/MacOS/meshdesk --install-autostart` / `--autostart-status` / `--uninstall-autostart`（日志位于 `~/Library/Logs/meshdesk/`）

## 远控窗口快捷键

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

单窗口多标签壳层额外提供全局快捷导航（远控视口正在转发键盘时自动避让，不抢占远端热键）：`Ctrl/Cmd + 1..9` 切换标签页、`Ctrl/Cmd + W` 关闭当前标签、`Ctrl/Cmd + T` 返回主页、`Ctrl/Cmd + ,` 打开设置、`Ctrl/Cmd + S` 保存设置、`Ctrl/Cmd + Shift + F` 切换沉浸全屏，以及分层 `Esc`（依次关闭弹窗 → 聊天抽屉 → 退出全屏）。

被控端桌面 UI 在线时支持**交互式呼入审批与本机协同**：
- 携带正确访问口令的无人值守连接直接放行；携带错误口令立即拒绝并计入防爆破限流；
- 未携带口令的协助请求会在被控桌面弹出 30 秒倒计时逐项授权窗（可独立勾选键鼠操控、音频回传、文件传输与剪贴板同步，超时默认拒绝）；
- 被控期间左下角悬浮展示「正在被控」胶囊，可展开双向聊天抽屉直接回复主控端，或一键强制断开当前接入。

## 独立 QUIC 文件传输

上传与下载均受限于远端 `--transfer-dir`（默认 `meshdesk-shared`），内置安全相对路径校验、符号链接越界拦截、配额校验、`.meshdesk.part` 断点续传、递归目录上传与临时文件原子落盘。可在主页设备卡片或远控悬浮工具栏点击「文件」直接打开**独立多标签文件传输视图**（支持原生拖放上传、关键词筛选、实时进度条与逐文件下载），传输过程依据当前视频 RTT 自动节流，避免大文件抢占画面与键鼠带宽。

```bash
# 查看远端共享目录文件列表（含子目录）
/Applications/MeshDesk.app/Contents/MacOS/meshdesk --list-remote-files

# 上传本地文件或整个目录到远端共享目录（可选 --remote-name 重命名，中断后重跑自动断点续传）
/Applications/MeshDesk.app/Contents/MacOS/meshdesk --send-file ./report.zip

# 从远端共享目录下载文件到本地（支持子目录相对路径与断点续传）
/Applications/MeshDesk.app/Contents/MacOS/meshdesk --pull-file report.zip --out ./downloaded-report.zip
```

## 配置文件与命令行参数

完整配置项、默认值与合法边界见 [`meshdesk.toml.example`](../meshdesk.toml.example)。命令行参数优先级高于环境变量与配置文件：

| 参数 | 环境变量 | 适用角色 | 说明 |
| :--- | :--- | :--- | :--- |
| `--config <路径>` | — | 通用 | 指定配置文件路径（默认读取应用数据目录下 `meshdesk.toml`） |
| `--host-only` / `--no-host` | — | 通用 | 仅静默后台被控（无窗口）/ 仅作主控端 |
| `--relay-url <URL>` | `MESHDESK_RELAY_URL` | 通用 | 自建中继地址 |
| `--relay-ca-cert <路径>` | `MESHDESK_RELAY_CA_CERT` | 通用 | 可选：无域名私有 CA 模式下的自建根 CA 证书（PEM `.crt`/`.pem`）路径 |
| `--key-path <路径>` | `MESHDESK_KEY_PATH` | 通用 | 持久化私钥路径（默认 `meshdesk.key`，迁移入系统密钥库后自动清理明文） |
| `--access-token <口令>` | `MESHDESK_ACCESS_TOKEN` | 通用 | 会话访问口令 |
| `--enable-n0-discovery` | — | 通用 | 指定自建中继时仍同时启用 n0 公共发现服务 |
| `--install-autostart` / `--uninstall-autostart` / `--autostart-status` | — | 通用 | 安装、卸载或查询开机后台自启状态 |
| `--uninstall-all` | — | 通用 | 一键彻底卸载并清理本机进程、开机自启、系统密钥库条目、配置、私钥、缓存、偏好（macOS `cfprefsd` + TCC 隐私重置）、日志、临时文件与应用程序本体 |
| `--list-monitors` | — | 通用 | 列出本机显示器编号与分辨率后退出 |
| `--allow-peer <ID>` | — | 被控 | 允许连入的远端 `Endpoint ID` 白名单（可重复传入） |
| `--transfer-dir <目录>` | `MESHDESK_TRANSFER_DIR` | 被控 | 文件传输共享目录（默认 `meshdesk-shared`） |
| `--no-input` / `--no-file-transfer` | — | 被控 | 禁用远端键鼠注入 / 禁用文件传输服务 |
| `--no-clipboard` / `--no-audio` | — | 通用 | 禁用双向剪贴板 / 禁用实时音频 |
| `--peer-id <ID>` | `MESHDESK_PEER_ID` | 主控 | 远端节点的固定 `EndpointId`（与 `--ticket` 二选一） |
| `--ticket <TICKET>` | — | 主控 | 远端节点的完整 `Ticket`（与 `--peer-id` 二选一） |
| `--send-file <本地路径>` / `--remote-name <远端名>` | — | 主控 | 上传本地文件或目录到远端共享目录，可选指定远端保存名 |
| `--pull-file <远端名>` / `--out <本地路径>` | — | 主控 | 从远端共享目录下载文件到本地，可选指定保存路径 |
| `--list-remote-files` | — | 主控 | 列出远端共享目录中的所有可下载文件 |
| `--max-width <像素>` / `--fps <帧率>` | — | 主控 | 最大编码宽度（默认 `1280`，`0` 为原生）/ 目标帧率（`1..=60`，配置建议 `5..=60`，默认 `30`） |
| `--bitrate-kbps <码率>` / `--monitor <编号>` | — | 主控 | 直连码率上限（默认 `4000`）/ 初始显示器编号（默认 `0`） |
| `--view-only` / `--no-reconnect` | — | 主控 | 启动即仅观看 / 关闭断线自动重连 |
| `--check-relay` | — | 诊断 | 检测中继服务器 WebSocket `/relay` 连通性与握手延迟（不依赖公网 `/ping` 或 `/generate_204`） |
| `--ping-only` / `--count <次数>` / `--interval-ms <毫秒>` | — | 诊断 | 网络连通性与打洞延迟探测（可配置探测次数与间隔） |
| `--interactive` | — | 诊断 | 交互式文本回显测试 |
| （配置文件 `codec_backend`） | `MESHDESK_CODEC_BACKEND` | 通用 | H.264 编解码后端策略：`auto`（硬件优先+软编回退，默认）/ `hw` / `sw`（支持 macOS VideoToolbox 与 Windows Media Foundation） |

## 桌面端资源占用硬限制

| 维度 | 硬限制策略 |
| :--- | :--- |
| **CPU** | 异步线程池 `1–2` worker + 最多 `4` 阻塞线程；优先启用 macOS VideoToolbox / Windows Media Foundation 硬件 H.264（OpenH264 软编自适应线程上限）；单遍 LUT `I420/NV12 → RGBA8`；静止画面跳过编码并降频至 300ms，收到输入立即 `<5ms` 瞬时唤醒；单路并发视频 + 最多 2 路并发上传 |
| **内存** | 线程栈 `1 MiB`；全局 RGBA 帧缓冲池上限 3 帧、零分配局部 GPU 纹理上传（`set_partial`），后台标签暂停解码释放 GPU 纹理；I420/RGBA 缓冲区零分配复用并自动 `shrink_to`；音频队列上限 ~80 ms；协议帧上限收紧（视频 `4 MiB` / 控制 `512 KiB` / 聊天 `8 KiB` / 音频 `8 KiB`） |
| **磁盘** | Release 开启 `panic=abort` + LTO + strip；共享目录默认单文件 `≤256 MiB`、总额 `≤1024 MiB`；截图目录默认 `≤100 MiB`（超限淘汰旧图）；启动自动清理 >1 小时残留 `.meshdesk.part` 并截断超 `5 MiB` 日志 |

## 常见问题排查

| 现象 | 原因与解决方法 |
| :--- | :--- |
| 标题栏一直显示 `RELAY` 未升级 `DIRECT` | 至少一端处于严格对称 NAT 或防火墙屏蔽出站 UDP；此时自动走 443 TLS 中继兜底，ABR 自动控流维持低延迟 |
| macOS 首次打开提示「无法验证开发者 / 已损坏」 | 终端执行 `xattr -dr com.apple.quarantine /Applications/MeshDesk.app` 后重新打开 |
| macOS 被控端黑屏或无法操控键鼠 | 在 **系统设置 → 隐私与安全性** 为 **MeshDesk** 开启 **屏幕录制** 与 **辅助功能** 权限 |
| macOS 被控端无系统声音回传 | Windows 默认通过 WASAPI Loopback 采集系统音；macOS 采集默认输入设备，可安装 BlackHole 等虚拟音频设备并设为默认输入 |
| Windows 被控端无法点击管理员弹窗（UAC）或锁屏界面 | 以管理员权限运行 `--install-autostart` 注册 `MeshDeskService` 系统服务（`LocalSystem`），即可完整支持开机未登录、锁屏输入密码、UAC 操控与远控工具栏一键发送 `Ctrl+Alt+Del` (SAS) |
| macOS 被控端锁屏后提示「被控端已锁屏或处于安全桌面」 | macOS 在锁屏与系统密码框期间启用 `Secure Event Input` 拦截非特权输入，本地解锁后远控画面与键鼠将自动恢复（也可按 `<前缀> + W` 唤醒屏幕） |
