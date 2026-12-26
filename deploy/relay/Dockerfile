# Multi-stage Dockerfile for self-hosted meshdesk-relay (iroh-relay + B/S Web Admin Console)
FROM rust:1.91-bookworm AS builder

RUN cargo install --locked iroh-relay --version 1.7.0 --features server --root /out \
    && (strip /out/bin/iroh-relay || true)

FROM debian:bookworm-slim

ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    TOKIO_WORKER_THREADS=2

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates python3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --no-create-home --shell /usr/sbin/nologin relay \
    && mkdir -p /app /app/certs /app/data /app/admin_ui \
    && chown -R relay:relay /app

COPY --from=builder /out/bin/iroh-relay /usr/local/bin/iroh-relay
COPY entrypoint.sh /usr/local/bin/entrypoint.sh
COPY admin_server.py /usr/local/bin/admin_server.py
COPY admin_ui/index.html /app/admin_ui/index.html
RUN chmod +x /usr/local/bin/entrypoint.sh /usr/local/bin/admin_server.py \
    && chown -R relay:relay /app/admin_ui

WORKDIR /app
USER relay

# 8081: ACME HTTP (mapped from host 80), 8443: HTTPS TLS relay (mapped from host 443), 7842/udp: QUIC addr discovery, 3340: dev HTTP relay, 8080: B/S Web Admin Console
EXPOSE 8081 8443 7842/udp 3340 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["python3", "/usr/local/bin/admin_server.py", "--healthcheck"]

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
