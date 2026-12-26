#!/usr/bin/env python3
"""生成单文件自包含的 deploy/relay/docker-compose.yml。

在 Linux 服务器上只需拉取这一个 docker-compose.yml，即可通过
`docker compose up -d --build` 直接在本地构建并运行 meshdesk-relay 容器
（内置 iroh-relay 1.7.0 与 B/S 中文管理控制台，无需解压压缩包、无需登录私有仓库）。
"""

from __future__ import annotations

import base64
import gzip
import io
import tarfile
from pathlib import Path

RELAY_DIR = Path(__file__).resolve().parent
OUTPUT_PATH = RELAY_DIR / "docker-compose.yml"

EMBEDDED_FILES = [
    ("entrypoint.sh", "usr/local/bin/entrypoint.sh", 0o755),
    ("admin_server.py", "usr/local/bin/admin_server.py", 0o755),
    ("admin_ui/index.html", "app/admin_ui/index.html", 0o644),
]


def build_payload_b64() -> str:
    tar_buf = io.BytesIO()
    with tarfile.open(fileobj=tar_buf, mode="w") as tf:
        for rel_src, arcname, mode in EMBEDDED_FILES:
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


def render_compose(b64: str) -> str:
    assert "$" not in b64, "base64 payload must not contain '$'"
    chunks = format_b64_chunks(b64)
    return f"""# MeshDesk Linux 中继服务器 · 单文件自包含 Docker Compose 部署配置
#
# 使用方式（Linux 服务器只需下载本文件，无需额外脚本或解压部署包）：
#   1. 编辑下方 environment，或在同目录新建 .env 文件覆盖配置
#   2. 一键构建并后台启动：
#        docker compose up -d --build
#   3. 查看发布地址与 B/S 管理台随机登录口令：
#        docker compose logs -f meshdesk-relay

services:
  meshdesk-relay:
    container_name: meshdesk-relay
    image: meshdesk-relay:local
    restart: unless-stopped
    # 严格限制容器资源占用：默认 256MB 内存（禁 swap）、1 核 CPU、128 进程数、32MB /tmp 与 30MB 日志上限
    mem_limit: ${{RELAY_MEM_LIMIT:-256m}}
    memswap_limit: ${{RELAY_MEM_LIMIT:-256m}}
    cpus: ${{RELAY_CPU_LIMIT:-1.0}}
    pids_limit: 128
    cap_drop:
      - ALL
    cap_add:
      - NET_BIND_SERVICE
    security_opt:
      - no-new-privileges:true
    sysctls:
      net.ipv4.ip_unprivileged_port_start: 0
    tmpfs:
      - /tmp:rw,noexec,nosuid,size=32m
    logging:
      driver: json-file
      options:
        max-size: "10m"
        max-file: "3"
    healthcheck:
      test: ["CMD", "python3", "/usr/local/bin/admin_server.py", "--healthcheck"]
      interval: 30s
      timeout: 5s
      retries: 3
      start_period: 15s
    env_file:
      - path: .env
        required: false
    environment:
      # tls（生产推荐，需配置 RELAY_DOMAIN 自动签发 443 证书）或 dev（无域名时用公网 IP:3340 快速联调）
      RELAY_MODE: ${{RELAY_MODE:-tls}}
      RELAY_DOMAIN: ${{RELAY_DOMAIN:-}}
      RELAY_EMAIL: ${{RELAY_EMAIL:-admin@localhost}}
      RELAY_PUBLIC_IP: ${{RELAY_PUBLIC_IP:-<YOUR_VPS_IP>}}
      # 逗号分隔的节点 ID 白名单（可留空，启动后在 B/S 管理台在线添加）
      RELAY_ALLOWLIST: ${{RELAY_ALLOWLIST:-}}
      # B/S 中文 Web 管理台开关、端口与登录口令（口令留空将自动生成并打印在启动日志中）
      RELAY_ADMIN_ENABLE: ${{RELAY_ADMIN_ENABLE:-true}}
      RELAY_ADMIN_PORT: ${{RELAY_ADMIN_PORT:-8080}}
      RELAY_ADMIN_TOKEN: ${{RELAY_ADMIN_TOKEN:-}}
      # 限制 iroh-relay 异步工作线程数，防止多核机器空耗内存与 CPU
      TOKIO_WORKER_THREADS: ${{TOKIO_WORKER_THREADS:-2}}
    ports:
      - "80:80"
      - "443:443"
      - "7842:7842/udp"
      - "3340:3340"
      - "${{RELAY_ADMIN_BIND_HOST:-0.0.0.0}}:${{RELAY_ADMIN_PORT:-8080}}:${{RELAY_ADMIN_PORT:-8080}}"
    volumes:
      - ./certs:/app/certs
      - ./data:/app/data
      # 如需以只读方式完全接管静态配置，可取消下面注释（将禁用 B/S 在线保存）：
      # - ./relay.toml:/app/relay.toml:ro
    build:
      context: .
      dockerfile_inline: |
        # 自动生成的自包含多阶段构建（请勿手工编辑下方内嵌载荷；修改源码后运行 build_standalone_compose.py 重新生成）
        FROM rust:1.91-bookworm AS builder

        RUN cargo install --locked iroh-relay --version 1.7.0 --features server --root /out \\
            && (strip /out/bin/iroh-relay || true)

        FROM debian:bookworm-slim

        ENV PYTHONDONTWRITEBYTECODE=1 \\
            PYTHONUNBUFFERED=1 \\
            TOKIO_WORKER_THREADS=2

        RUN apt-get update \\
            && apt-get install -y --no-install-recommends ca-certificates python3 \\
            && rm -rf /var/lib/apt/lists/* \\
            && useradd --system --no-create-home --shell /usr/sbin/nologin relay \\
            && mkdir -p /app /app/certs /app/data /app/admin_ui \\
            && chown -R relay:relay /app

        COPY --from=builder /out/bin/iroh-relay /usr/local/bin/iroh-relay

        RUN printf '%s' \\
{chunks}
          | base64 -d | tar -xz -C / \\
          && chmod +x /usr/local/bin/entrypoint.sh /usr/local/bin/admin_server.py \\
          && chown -R relay:relay /app/admin_ui

        WORKDIR /app
        USER relay

        # 80: ACME HTTP, 443: HTTPS TLS 中继, 7842/udp: QUIC 地址发现, 3340: 开发模式 HTTP 中继, 8080: B/S 管理台
        EXPOSE 80 443 7842/udp 3340 8080

        ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
"""


def main() -> None:
    b64 = build_payload_b64()
    content = render_compose(b64)
    OUTPUT_PATH.write_text(content, encoding="utf-8")
    print(f"Generated {OUTPUT_PATH} ({len(content)} bytes, payload {len(b64)} base64 chars)")


if __name__ == "__main__":
    main()
