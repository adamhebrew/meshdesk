#!/usr/bin/env sh
# 生成用于无域名公网 IP 中继的私有 Root CA + IP SAN 服务端证书（兼容 OpenSSL 1.1.1+ / 3.x）
# 用法：sh deploy/relay/gen_ip_ca_cert.sh <公网IP> [输出目录，默认 ./certs]

set -eu

if [ "$#" -lt 1 ] || [ -z "$1" ]; then
    echo "用法: $0 <公网IP> [输出目录，默认 ./certs]" >&2
    echo "示例: $0 122.51.90.190 ./certs" >&2
    exit 1
fi

PUBLIC_IP="$1"
OUT_DIR="${2:-./certs}"

case "$PUBLIC_IP" in
    *[!0-9a-fA-F.:]*)
        echo "错误: 无效的 IP 地址 '$PUBLIC_IP'（仅支持纯 IPv4 或 IPv6，请勿包含端口或协议前缀）" >&2
        exit 1
        ;;
esac

if ! command -v openssl >/dev/null 2>&1; then
    echo "错误: 未找到 openssl，请先安装（如 apt install openssl 或 yum install openssl）" >&2
    exit 1
fi

mkdir -p "$OUT_DIR"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

cat > "$TMP_DIR/ca.cnf" << 'EOF'
[req]
distinguished_name = dn
x509_extensions = v3_ca
prompt = no

[dn]
CN = MeshDesk Private Relay Root CA

[v3_ca]
basicConstraints = critical, CA:TRUE, pathlen:0
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
EOF

cat > "$TMP_DIR/server.cnf" << EOF
[req]
distinguished_name = dn
req_extensions = v3_req
prompt = no

[dn]
CN = ${PUBLIC_IP}

[v3_req]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = serverAuth
subjectAltName = IP:${PUBLIC_IP}
EOF

# 1. 若尚未存在私有 Root CA，则新生成（复用已有 CA 可避免更换 IP 时重新分发根证书）
if [ ! -f "$OUT_DIR/ca.key" ] || [ ! -f "$OUT_DIR/ca.crt" ]; then
    openssl ecparam -name prime256v1 -genkey -noout -out "$OUT_DIR/ca.key"
    chmod 600 "$OUT_DIR/ca.key"
    openssl req -x509 -new -key "$OUT_DIR/ca.key" -sha256 -days 3650 \
        -config "$TMP_DIR/ca.cnf" \
        -out "$OUT_DIR/ca.crt"
    echo "[OK] 已生成私有 Root CA: $OUT_DIR/ca.crt"
else
    echo "[INFO] 复用已有私有 Root CA: $OUT_DIR/ca.crt"
fi

# 2. 签发带 IP SAN 的服务端证书（825 天）
openssl ecparam -name prime256v1 -genkey -noout -out "$OUT_DIR/server.key"
chmod 600 "$OUT_DIR/server.key"
openssl req -new -key "$OUT_DIR/server.key" \
    -config "$TMP_DIR/server.cnf" \
    -out "$TMP_DIR/server.csr"

openssl x509 -req -in "$TMP_DIR/server.csr" \
    -CA "$OUT_DIR/ca.crt" -CAkey "$OUT_DIR/ca.key" -CAcreateserial \
    -out "$OUT_DIR/server.crt" -days 825 -sha256 \
    -extfile "$TMP_DIR/server.cnf" -extensions v3_req

# 供容器内非 root 进程读取（私钥仅宿主机/容器可读）
chmod 644 "$OUT_DIR/ca.crt" "$OUT_DIR/server.crt"
chmod 600 "$OUT_DIR/server.key"

# 3. 校验证书链与 SAN
openssl verify -CAfile "$OUT_DIR/ca.crt" "$OUT_DIR/server.crt"
echo ""
echo "=== 证书生成完成 ==="
echo "  服务端证书: $OUT_DIR/server.crt (SAN=IP:${PUBLIC_IP})"
echo "  服务端私钥: $OUT_DIR/server.key"
echo "  客户端根CA: $OUT_DIR/ca.crt（请安全分发至各 MeshDesk 客户端导入）"
echo ""
echo "下一步："
echo "  1. 在 .env 中设置："
echo "       RELAY_TLS_MODE=private-ca"
echo "       RELAY_TLS_PORT=8443"
echo "  2. 启动中继：docker compose up -d --build"
echo "  3. 客户端填写中继地址 https://${PUBLIC_IP}:8443 并导入 ca.crt"
