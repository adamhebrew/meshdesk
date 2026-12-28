#!/bin/sh
set -eu

# 纯中继模式配置路径解析：
# 1. 显式指定 RELAY_CONFIG_PATH 时优先使用（文件不存在时自动生成）
# 2. 若用户手动挂载了 /app/relay.toml 或 /app/data/relay.toml 则只读沿用
# 3. 其余情况每次启动动态写入容器内 tmpfs /tmp/relay.toml，
#    避免宿主机 ./data 绑定挂载的 root:root 权限冲突，并确保 .env 中 RELAY_ALLOWLIST 变更重启即生效
AUTO_GENERATED=0
if [ -n "${RELAY_CONFIG_PATH:-}" ]; then
    CONFIG_PATH="$RELAY_CONFIG_PATH"
elif [ -f /app/relay.toml ]; then
    CONFIG_PATH="/app/relay.toml"
elif [ -f /app/data/relay.toml ]; then
    CONFIG_PATH="/app/data/relay.toml"
else
    CONFIG_PATH="/tmp/relay.toml"
    AUTO_GENERATED=1
fi

RELAY_ALLOWLIST="${RELAY_ALLOWLIST:-}"
RELAY_HTTP_PORT="${RELAY_HTTP_PORT:-3340}"

if [ "$AUTO_GENERATED" = "1" ] || [ ! -f "$CONFIG_PATH" ]; then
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
