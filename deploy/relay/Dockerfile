# Multi-stage Dockerfile for self-hosted drift-relay (iroh-relay on Linux)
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
COPY entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh

WORKDIR /app
USER relay

# 80: ACME HTTP, 443: HTTPS TLS relay, 7842/udp: QUIC addr discovery, 3340: dev HTTP relay
EXPOSE 80 443 7842/udp 3340

ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
