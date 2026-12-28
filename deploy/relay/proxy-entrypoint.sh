#!/usr/bin/env sh
# 根据 RELAY_TLS_MODE 选择对应的 Caddyfile：
# - domain (默认): 域名自动 ACME TLS 1.3 证书
# - ip-acme: 公网裸 IP Let's Encrypt 6 天短周期 IP SAN 证书（需放行 80/443）
# - private-ca: 挂载 ./certs/server.{crt,key} 私有 CA IP SAN 证书（支持自定义 RELAY_TLS_PORT，如 8443）

set -eu

MODE="${RELAY_TLS_MODE:-domain}"

case "$MODE" in
    domain)
        CFG="/etc/caddy/Caddyfile"
        ;;
    ip-acme)
        CFG="/etc/caddy/Caddyfile.ip-acme"
        ;;
    private-ca)
        CFG="/etc/caddy/Caddyfile.private-ca"
        if [ ! -f /etc/caddy/certs/server.crt ] || [ ! -f /etc/caddy/certs/server.key ]; then
            echo "ERROR: RELAY_TLS_MODE=private-ca requires ./certs/server.crt and ./certs/server.key (run gen_ip_ca_cert.sh first)" >&2
            exit 1
        fi
        ;;
    *)
        echo "ERROR: Unsupported RELAY_TLS_MODE='$MODE' (expected: domain | ip-acme | private-ca)" >&2
        exit 1
        ;;
esac

exec caddy run --config "$CFG" --adapter caddyfile
