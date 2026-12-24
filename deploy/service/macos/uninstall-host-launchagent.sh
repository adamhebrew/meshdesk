#!/usr/bin/env bash
set -euo pipefail

LABEL="com.drift.host"
PLIST_PATH="$HOME/Library/LaunchAgents/${LABEL}.plist"
UID_NUM="$(id -u)"

launchctl bootout "gui/${UID_NUM}" "$PLIST_PATH" 2>/dev/null || true
rm -f "$PLIST_PATH"

echo "已停止并移除 macOS LaunchAgent：${LABEL}"
