#!/bin/sh
set -eu

CONFIG_PATH="${RELAY_CONFIG_PATH:-/app/relay.toml}"
RELAY_MODE="${RELAY_MODE:-tls}"
RELAY_DOMAIN="${RELAY_DOMAIN:-}"
RELAY_EMAIL="${RELAY_EMAIL:-admin@localhost}"
RELAY_ALLOWLIST="${RELAY_ALLOWLIST:-}"
RELAY_DEV_PORT="${RELAY_DEV_PORT:-3340}"
RELAY_PUBLIC_IP="${RELAY_PUBLIC_IP:-<YOUR_VPS_IP>}"

# 若未手动挂载 relay.toml，则按环境变量自动生成配置
if [ ! -f "$CONFIG_PATH" ]; then
    if [ "$RELAY_MODE" = "tls" ] && [ -n "$RELAY_DOMAIN" ]; then
        cat > "$CONFIG_PATH" <<EOF
enable_relay = true
enable_quic_addr_discovery = true
http_bind_addr = "[::]:80"
enable_metrics = false

[tls]
hostname = "${RELAY_DOMAIN}"
cert_mode = "LetsEncrypt"
cert_dir = "/app/certs"
contact = "${RELAY_EMAIL}"
prod_tls = true
https_bind_addr = "[::]:443"
quic_bind_addr = "[::]:7842"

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
fi

# 计算需要发布给主控端与被控端的 Relay URL
if [ "$RELAY_MODE" = "tls" ] && [ -n "$RELAY_DOMAIN" ]; then
    SCHEME="https"
    PUBLISHED_URL="${SCHEME}://${RELAY_DOMAIN}"
    MODE_DESC="TLS 生产模式 (443 HTTPS + 7842/udp QUIC 地址发现)"
    EXTRA_ARGS="--config-path ${CONFIG_PATH}"
else
    SCHEME="http"
    PUBLISHED_URL="${SCHEME}://${RELAY_PUBLIC_IP}:${RELAY_DEV_PORT}"
    MODE_DESC="开发/无域名模式 (HTTP :${RELAY_DEV_PORT}，适合先用公网 IP 快速联调)"
    EXTRA_ARGS="--dev"
fi

if [ -n "$RELAY_ALLOWLIST" ]; then
    ACCESS_DESC="已启用白名单 (${RELAY_ALLOWLIST})"
else
    ACCESS_DESC="未配置白名单（首次联调后请将主/被控端 Endpoint ID 填入 RELAY_ALLOWLIST 或 relay.toml）"
fi

cat <<EOF
========================================================================
drift-relay 中继容器已启动
========================================================================
运行模式   : ${MODE_DESC}
访问控制   : ${ACCESS_DESC}
发布地址   : ${PUBLISHED_URL}

------------------------------------------------------------------------
[1] 发布给被控端 (Windows / drift-host) 的配置与命令：
------------------------------------------------------------------------
  drift.toml ([host] 段):
    relay_url = "${PUBLISHED_URL}"

  或命令行直接启动:
    drift-host-windows-x86_64.exe --relay-url ${PUBLISHED_URL}

------------------------------------------------------------------------
[2] 发布给主控端 (Windows / macOS arm64 / drift-client) 的配置与命令：
------------------------------------------------------------------------
  drift.toml ([client] 段):
    relay_url = "${PUBLISHED_URL}"
    peer_id   = "<填入被控端首次启动打印的 Endpoint ID>"

  或命令行直接启动:
    drift-client --relay-url ${PUBLISHED_URL} --peer-id <HOST_ENDPOINT_ID>
    (首次联调也可直接用被控端打印的 --ticket <HOST_TICKET>)

========================================================================
EOF

# shellcheck disable=SC2086
exec /usr/local/bin/iroh-relay ${EXTRA_ARGS}
