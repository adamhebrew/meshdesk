# Multi-stage Dockerfile for pure stealth meshdesk-relay (iroh-relay only, no admin UI, no Python)
FROM rust:1.91-bookworm AS builder

RUN cargo install --locked iroh-relay --version 1.7.0 --features server --root /out \
    && (strip /out/bin/iroh-relay || true)

FROM debian:bookworm-slim

ENV TOKIO_WORKER_THREADS=2

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --no-create-home --shell /usr/sbin/nologin relay \
    && mkdir -p /app /app/data \
    && chown -R relay:relay /app

COPY --from=builder /out/bin/iroh-relay /usr/local/bin/iroh-relay
COPY entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh

WORKDIR /app
USER relay

# 仅在容器内网暴露 HTTP 中继端口 3340，由前置 443 伪装反代统一终结 TLS 1.3 并透传 WebSocket
EXPOSE 3340

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/bin/bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/3340 && printf 'GET /generate_204 HTTP/1.1\\r\\nHost: localhost\\r\\nConnection: close\\r\\n\\r\\n' >&3 && head -n1 <&3 | grep -q 204"]

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
