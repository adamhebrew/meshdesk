#!/bin/sh
set -eu

# 纯中继模式配置路径解析：
# 1. 显式指定 RELAY_CONFIG_PATH 时优先使用
# 2. 若用户手动挂载了 /app/relay.toml 或 /app/data/relay.toml 则直接沿用
# 3. 若 /app/data 可写则自动生成 /app/data/relay.toml；
#    当宿主机 bind-mount ./data 属主为 root:root (0755) 导致非 root 用户 relay 不可写时，
#    自动回退到可写 tmpfs (/tmp/relay.toml)，避免 Permission denied 启动失败。
if [ -n "${RELAY_CONFIG_PATH:-}" ]; then
    CONFIG_PATH="$RELAY_CONFIG_PATH"
elif [ -f /app/relay.toml ]; then
    CONFIG_PATH="/app/relay.toml"
elif [ -f /app/data/relay.toml ]; then
    CONFIG_PATH="/app/data/relay.toml"
elif [ -w /app/data ]; then
    CONFIG_PATH="/app/data/relay.toml"
else
    CONFIG_PATH="/tmp/relay.toml"
fi

RELAY_ALLOWLIST="${RELAY_ALLOWLIST:-}"
RELAY_HTTP_PORT="${RELAY_HTTP_PORT:-3340}"

if [ ! -f "$CONFIG_PATH" ]; then
    mkdir -p "$(dirname "$CONFIG_PATH")"
    cat > "$CONFIG_PATH" <<EOF
# Pure stealth iroh-relay configuration (behind 443 TLS reverse proxy)
enable_relay = true
enable_quic_addr_discovery = false
http_bind_addr = "0.0.0.0:${RELAY_HTTP_PORT}"
enable_metrics = false

[limits.client.rx]
bytes_per_second = 10485760
max_burst_bytes = 20971520
EOF

    if [ -n "$RELAY_ALLOWLIST" ]; then
        printf '\n[access]\nallowlist = [\n' >> "$CONFIG_PATH"
        OLD_IFS="$IFS"
        IFS=','
        for id in $RELAY_ALLOWLIST; do
            trimmed=$(printf '%s' "$id" | tr -d '[:space:]')
            if [ -n "$trimmed" ]; then
                printf '    "%s",\n' "$trimmed" >> "$CONFIG_PATH"
            fi
        done
        IFS="$OLD_IFS"
        printf ']\n' >> "$CONFIG_PATH"
    fi
fi

exec /usr/local/bin/iroh-relay --config-path "$CONFIG_PATH"
