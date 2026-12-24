# Multi-stage Dockerfile for self-hosted iroh-relay (Linux)
FROM rust:1.91-bookworm AS builder

RUN cargo install --locked iroh-relay --version 1.7.0 --features server --root /out

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --no-create-home --shell /usr/sbin/nologin relay \
    && mkdir -p /app /app/certs \
    && chown -R relay:relay /app

COPY --from=builder /out/bin/iroh-relay /usr/local/bin/iroh-relay

WORKDIR /app
USER relay

# HTTP (ACME challenge), HTTPS (TLS relay), UDP (QUIC addr discovery)
EXPOSE 80 443 7842/udp

ENTRYPOINT ["/usr/local/bin/iroh-relay"]
CMD ["--config-path", "/app/relay.toml"]
