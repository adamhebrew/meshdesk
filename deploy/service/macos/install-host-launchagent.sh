#!/usr/bin/env bash
set -euo pipefail

# 将统一应用 drift-macos-arm64 注册为当前用户的 macOS LaunchAgent（以 --host-only 登录后后台自启，崩溃自动拉起）。
# 说明：macOS 屏幕录制、辅助功能与 CoreAudio 权限绑定在用户 Aqua GUI 会话中，必须使用 LaunchAgent 而非 root LaunchDaemon。

LABEL="com.drift.host"
BIN_PATH="${1:-$(pwd)/drift-macos-arm64}"
WORK_DIR="${2:-$(dirname "$BIN_PATH")}"

if [[ ! -f "$BIN_PATH" ]]; then
  echo "错误：未找到可执行文件 $BIN_PATH" >&2
  echo "用法：$0 [/path/to/drift-macos-arm64] [/path/to/workdir]" >&2
  exit 1
fi

BIN_PATH="$(cd "$(dirname "$BIN_PATH")" && pwd)/$(basename "$BIN_PATH")"
WORK_DIR="$(cd "$WORK_DIR" && pwd)"

chmod +x "$BIN_PATH"
xattr -d com.apple.quarantine "$BIN_PATH" 2>/dev/null || true

LOG_DIR="$HOME/Library/Logs/drift"
PLIST_DIR="$HOME/Library/LaunchAgents"
PLIST_PATH="$PLIST_DIR/${LABEL}.plist"
mkdir -p "$LOG_DIR" "$PLIST_DIR"

cat > "$PLIST_PATH" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>${LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>${BIN_PATH}</string>
        <string>--host-only</string>
    </array>
    <key>WorkingDirectory</key>
    <string>${WORK_DIR}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ThrottleInterval</key>
    <integer>5</integer>
    <key>StandardOutPath</key>
    <string>${LOG_DIR}/drift-host.out.log</string>
    <key>StandardErrorPath</key>
    <string>${LOG_DIR}/drift-host.err.log</string>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
EOF

UID_NUM="$(id -u)"
launchctl bootout "gui/${UID_NUM}" "$PLIST_PATH" 2>/dev/null || true
launchctl bootstrap "gui/${UID_NUM}" "$PLIST_PATH"
launchctl kickstart -k "gui/${UID_NUM}/${LABEL}"

echo "============================================================"
echo "drift macOS LaunchAgent 已安装并启动！"
echo "服务标签 : ${LABEL}"
echo "程序路径 : ${BIN_PATH} --host-only"
echo "工作目录 : ${WORK_DIR}"
echo "输出日志 : ${LOG_DIR}/drift-host.out.log"
echo "错误日志 : ${LOG_DIR}/drift-host.err.log"
echo "权限提示 : 请在 系统设置 -> 隐私与安全性 中为该程序开启【屏幕录制】与【辅助功能】权限"
echo "============================================================"
