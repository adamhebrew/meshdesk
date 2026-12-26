#!/bin/sh
set -eu

# 持久化配置路径解析（保持向后兼容）：
# 1. 显式指定 RELAY_CONFIG_PATH 时优先使用
# 2. 若用户手动挂载了旧路径 /app/relay.toml 则继续沿用
# 3. 默认写入持久化数据卷 /app/data/relay.toml（容器重建或升级镜像不丢失）
if [ -n "${RELAY_CONFIG_PATH:-}" ]; then
    CONFIG_PATH="$RELAY_CONFIG_PATH"
elif [ -f /app/relay.toml ]; then
    CONFIG_PATH="/app/relay.toml"
else
    CONFIG_PATH="/app/data/relay.toml"
fi
export RELAY_CONFIG_PATH="$CONFIG_PATH"

RELAY_MODE="${RELAY_MODE:-tls}"
RELAY_DOMAIN="${RELAY_DOMAIN:-}"
RELAY_EMAIL="${RELAY_EMAIL:-admin@localhost}"
RELAY_ALLOWLIST="${RELAY_ALLOWLIST:-}"
RELAY_DEV_PORT="${RELAY_DEV_PORT:-3340}"
RELAY_PUBLIC_IP="${RELAY_PUBLIC_IP:-<YOUR_VPS_IP>}"
RELAY_ADMIN_ENABLE="${RELAY_ADMIN_ENABLE:-true}"
RELAY_ADMIN_PORT="${RELAY_ADMIN_PORT:-8080}"
RELAY_ADMIN_TOKEN="${RELAY_ADMIN_TOKEN:-}"
RELAY_LOG_PATH="${RELAY_LOG_PATH:-/app/data/relay.log}"
export RELAY_LOG_PATH

if [ "$RELAY_ADMIN_ENABLE" = "true" ] && [ -z "$RELAY_ADMIN_TOKEN" ]; then
    RELAY_ADMIN_TOKEN=$(python3 -c "import secrets; print(secrets.token_urlsafe(18))")
    export RELAY_ADMIN_TOKEN
fi

# 若配置文件尚不存在，则按环境变量自动生成持久化配置
if [ ! -f "$CONFIG_PATH" ]; then
    if [ "$RELAY_MODE" = "tls" ] && [ -n "$RELAY_DOMAIN" ]; then
        mkdir -p "$(dirname "$CONFIG_PATH")"
        cat > "$CONFIG_PATH" <<EOF
enable_relay = true
enable_quic_addr_discovery = true
http_bind_addr = "[::]:8081"
enable_metrics = true
metrics_bind_addr = "127.0.0.1:9090"

[tls]
hostname = "${RELAY_DOMAIN}"
cert_mode = "LetsEncrypt"
cert_dir = "/app/certs"
contact = "${RELAY_EMAIL}"
prod_tls = true
https_bind_addr = "[::]:8443"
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

# 计算需要发布给主控端与被控端 C/S 客户端的 Relay URL
if [ "$RELAY_MODE" = "tls" ] && [ -n "$RELAY_DOMAIN" ]; then
    SCHEME="https"
    PUBLISHED_URL="${SCHEME}://${RELAY_DOMAIN}"
    ADMIN_HOST="${RELAY_DOMAIN}"
    MODE_DESC="TLS 生产模式 (443 HTTPS + 7842/udp QUIC 地址发现)"
    EXTRA_ARGS="--config-path ${CONFIG_PATH}"
else
    # iroh-relay --dev 固定监听 [::]:3340，避免自定义 RELAY_DEV_PORT 造成端侧地址误导
    if [ "$RELAY_DEV_PORT" != "3340" ]; then
        echo "[entrypoint] 注意：iroh-relay --dev 固定监听 3340 端口，已忽略 RELAY_DEV_PORT=${RELAY_DEV_PORT}" >&2
        RELAY_DEV_PORT="3340"
        export RELAY_DEV_PORT
    fi
    SCHEME="http"
    PUBLISHED_URL="${SCHEME}://${RELAY_PUBLIC_IP}:3340"
    ADMIN_HOST="${RELAY_PUBLIC_IP}"
    MODE_DESC="开发/无域名模式 (HTTP :3340，适合先用公网 IP 快速联调)"
    EXTRA_ARGS="--dev"
fi

if [ -n "$RELAY_ALLOWLIST" ]; then
    ACCESS_DESC="已启用白名单 (${RELAY_ALLOWLIST})"
else
    ACCESS_DESC="未配置白名单（首次联调后可在 B/S 管理台在线添加 Endpoint ID 白名单）"
fi

ADMIN_SCHEME="http"

cat <<EOF
========================================================================
meshdesk-relay 中继容器已启动（中继 B/S 管理 + 端侧 C/S 原生客户端）
========================================================================
运行模式   : ${MODE_DESC}
配置文件   : ${CONFIG_PATH}
日志落盘   : ${RELAY_LOG_PATH}
访问控制   : ${ACCESS_DESC}
发布地址   : ${PUBLISHED_URL}
EOF

if [ "$RELAY_ADMIN_ENABLE" = "true" ]; then
cat <<EOF
B/S 管理台 : ${ADMIN_SCHEME}://${ADMIN_HOST}:${RELAY_ADMIN_PORT}
管理口令   : ${RELAY_ADMIN_TOKEN}
EOF
fi

cat <<EOF

------------------------------------------------------------------------
[端侧接入] 在 Windows (.exe 安装版) / macOS (.dmg 安装版) MeshDesk 客户端：
------------------------------------------------------------------------
  打开 MeshDesk -> 「网络与安全」 -> 填入自建中继地址：
    ${PUBLISHED_URL}
  点击「保存配置」并重启应用即可启用私有中继。
========================================================================
EOF

if [ "$RELAY_ADMIN_ENABLE" = "true" ]; then
    exec python3 /usr/local/bin/admin_server.py
else
    # shellcheck disable=SC2086
    exec /usr/local/bin/iroh-relay ${EXTRA_ARGS}
fi
