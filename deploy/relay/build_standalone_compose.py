#!/usr/bin/env python3
"""生成单文件自包含的 deploy/relay/docker-compose.yml（纯中继 + 443 隐蔽伪装反代）。

特性：
- 彻底去除 Web 管理后台、Python 运行时、8080/3340/7842-udp 暴露面
- 对外仅暴露 TCP 80（ACME）与 TCP 443（TLS 1.3 + 普通静态站点伪装）
- 仅将带 `Upgrade: websocket` 的 `/relay` 透传至容器内网 `meshdesk-relay:3340`（公网关闭 `/ping` 与 `/generate_204`）
"""

from __future__ import annotations

import base64
import gzip
import io
import tarfile
from pathlib import Path

RELAY_DIR = Path(__file__).resolve().parent
OUTPUT_PATH = RELAY_DIR / "docker-compose.yml"


def build_tar_b64(entries: list[tuple[str, str, int]]) -> str:
    tar_buf = io.BytesIO()
    with tarfile.open(fileobj=tar_buf, mode="w") as tf:
        for rel_src, arcname, mode in entries:
            src = RELAY_DIR / rel_src
            data = src.read_bytes()
            info = tarfile.TarInfo(name=arcname)
            info.size = len(data)
            info.mode = mode
            info.mtime = 0
            info.uid = 0
            info.gid = 0
            info.uname = "root"
            info.gname = "root"
            tf.addfile(info, io.BytesIO(data))

    gz_bytes = gzip.compress(tar_buf.getvalue(), compresslevel=9, mtime=0)
    return base64.b64encode(gz_bytes).decode("ascii")


def format_b64_chunks(b64: str, width: int = 76) -> str:
    lines = []
    for i in range(0, len(b64), width):
        chunk = b64[i : i + width]
        lines.append(f"          '{chunk}' \\")
    return "\n".join(lines)


def render_compose(relay_b64: str, proxy_b64: str) -> str:
    assert "$" not in relay_b64 and "$" not in proxy_b64
    relay_chunks = format_b64_chunks(relay_b64)
    proxy_chunks = format_b64_chunks(proxy_b64)
    return f"""# MeshDesk Linux 纯中继服务器 · 443 隐蔽反代单文件部署配置
#
# 安全与抗企业 DPI 设计：
#   - 零 Web 管理台、零 Python 运行时、零 8080/3340/7842-udp 暴露面
#   - 对外仅开放 TCP 80（ACME 证书校验）与 TCP 443（TLS 1.3）
#   - 根路径 / 与非 WebSocket 探测请求返回中性静态页并剥离 Server 头
#   - 仅透传合法 WebSocket Upgrade (/relay) 至内网纯中继（公网关闭 /ping 与 /generate_204 探针暴露）
#
# 使用方式（Linux 服务器只需下载本文件）：
#   1. 在同目录创建 .env，填入中性域名 RELAY_DOMAIN（如 sync.example.com）与 RELAY_EMAIL
#   2. 一键构建并后台启动：
#        docker compose up -d --build
#   3. 端侧在 MeshDesk「设置 -> 网络与安全」填写 https://<你的域名>

services:
  meshdesk-relay:
    container_name: meshdesk-relay
    image: meshdesk-relay:local
    restart: unless-stopped
    mem_limit: ${{RELAY_MEM_LIMIT:-192m}}
    memswap_limit: ${{RELAY_MEM_LIMIT:-192m}}
    cpus: ${{RELAY_CPU_LIMIT:-1.0}}
    pids_limit: 64
    cap_drop:
      - ALL
    security_opt:
      - no-new-privileges:true
    tmpfs:
      - /tmp:rw,noexec,nosuid,size=16m
    logging:
      driver: json-file
      options:
        max-size: "10m"
        max-file: "3"
    expose:
      - "3340"
    healthcheck:
      test: ["CMD", "/bin/bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/3340 && printf 'GET /generate_204 HTTP/1.1\\r\\nHost: localhost\\r\\nConnection: close\\r\\n\\r\\n' >&3 && head -n1 <&3 | grep -q 204"]
      interval: 30s
      timeout: 5s
      retries: 3
      start_period: 10s
    env_file:
      - path: .env
        required: false
    environment:
      RELAY_ALLOWLIST: ${{RELAY_ALLOWLIST:-}}
      TOKIO_WORKER_THREADS: ${{TOKIO_WORKER_THREADS:-2}}
    # 默认无状态运行（动态配置写入容器内 tmpfs /tmp/relay.toml，避免宿主机 bind-mount 权限冲突）。
    # 如需以只读方式完全接管静态配置，可取消下面注释：
    # volumes:
    #   - ./relay.toml:/app/relay.toml:ro
    networks:
      - relay-internal
    build:
      context: .
      dockerfile_inline: |
        # 自动生成的纯中继镜像（修改源码后运行 build_standalone_compose.py 重新生成）
        FROM rust:1.91-bookworm AS builder

        RUN cargo install --locked iroh-relay --version 1.7.0 --features server --root /out \\
            && (strip /out/bin/iroh-relay || true)

        FROM debian:bookworm-slim

        ENV TOKIO_WORKER_THREADS=2

        RUN apt-get update \\
            && apt-get install -y --no-install-recommends ca-certificates \\
            && rm -rf /var/lib/apt/lists/* \\
            && useradd --system --no-create-home --shell /usr/sbin/nologin relay \\
            && mkdir -p /app /app/data \\
            && chown -R relay:relay /app

        COPY --from=builder /out/bin/iroh-relay /usr/local/bin/iroh-relay

        RUN printf '%s' \\
{relay_chunks}
          | base64 -d | tar -xz -C / \\
          && chmod +x /usr/local/bin/entrypoint.sh

        WORKDIR /app
        USER relay
        EXPOSE 3340
        ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]

  meshdesk-proxy:
    container_name: meshdesk-proxy
    image: meshdesk-proxy:local
    restart: unless-stopped
    depends_on:
      meshdesk-relay:
        condition: service_healthy
    mem_limit: 96m
    memswap_limit: 96m
    cpus: 0.5
    pids_limit: 64
    cap_drop:
      - ALL
    cap_add:
      - NET_BIND_SERVICE
    security_opt:
      - no-new-privileges:true
    logging:
      driver: json-file
      options:
        max-size: "10m"
        max-file: "3"
    env_file:
      - path: .env
        required: false
    environment:
      RELAY_DOMAIN: ${{RELAY_DOMAIN:-:443}}
      RELAY_EMAIL: ${{RELAY_EMAIL:-admin@localhost}}
    ports:
      - "80:80"
      - "443:443"
    volumes:
      - ./caddy_data:/data
      - ./caddy_config:/config
    networks:
      - relay-internal
    build:
      context: .
      dockerfile_inline: |
        FROM caddy:2.9-alpine
        RUN printf '%s' \\
{proxy_chunks}
          | base64 -d | tar -xz -C /

networks:
  relay-internal:
    driver: bridge
"""


def main() -> None:
    relay_b64 = build_tar_b64([("entrypoint.sh", "usr/local/bin/entrypoint.sh", 0o755)])
    proxy_b64 = build_tar_b64([("Caddyfile", "etc/caddy/Caddyfile", 0o644)])
    content = render_compose(relay_b64, proxy_b64)
    OUTPUT_PATH.write_text(content, encoding="utf-8")
    print(
        f"Generated {OUTPUT_PATH} ({len(content)} bytes, relay={len(relay_b64)}b64, proxy={len(proxy_b64)}b64)"
    )


if __name__ == "__main__":
    main()
