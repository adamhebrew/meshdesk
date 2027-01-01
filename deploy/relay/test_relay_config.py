"""纯中继与 TLS 反代配置安全基线测试（供 CI relay-check 自动校验）。"""

from __future__ import annotations

import unittest
from pathlib import Path

RELAY_DIR = Path(__file__).resolve().parent


class PureRelaySecurityBaselineTests(unittest.TestCase):
    def test_admin_console_files_are_removed(self) -> None:
        self.assertFalse((RELAY_DIR / "admin_server.py").exists())
        self.assertFalse((RELAY_DIR / "admin_ui").exists())
        self.assertFalse((RELAY_DIR / "test_admin_server.py").exists())

    def test_dockerfile_has_no_python_or_admin_ports(self) -> None:
        dockerfile = (RELAY_DIR / "Dockerfile").read_text(encoding="utf-8")
        self.assertNotIn("python3", dockerfile)
        self.assertNotIn("admin_server", dockerfile)
        self.assertNotIn("8080", dockerfile)
        self.assertNotIn("7842", dockerfile)
        self.assertIn("EXPOSE 3340", dockerfile)

    def test_entrypoint_disables_udp_discovery_and_metrics(self) -> None:
        script = (RELAY_DIR / "entrypoint.sh").read_text(encoding="utf-8")
        self.assertIn("enable_quic_addr_discovery = false", script)
        self.assertIn("enable_metrics = false", script)
        self.assertNotIn("admin_server", script)
        self.assertNotIn("python3", script)
        self.assertIn("RELAY_ALLOWLIST", script)
        self.assertIn('elif [ -w /app/data ]; then', script)
        self.assertIn('CONFIG_PATH="/tmp/relay.toml"', script)

    def test_all_caddyfiles_enforce_stealth_and_ws_only_routing(self) -> None:
        for name in ("Caddyfile", "Caddyfile.ip-acme", "Caddyfile.private-ca"):
            caddyfile = (RELAY_DIR / name).read_text(encoding="utf-8")
            self.assertIn("admin off", caddyfile, name)
            self.assertIn("-Server", caddyfile, name)
            self.assertIn("path /relay", caddyfile, name)
            self.assertIn("header Upgrade websocket", caddyfile, name)
            self.assertIn("reverse_proxy meshdesk-relay:3340", caddyfile, name)
            non_comment = "\n".join(
                line for line in caddyfile.splitlines() if not line.lstrip().startswith("#")
            )
            self.assertNotIn("/ping", non_comment, name)
            self.assertNotIn("/generate_204", non_comment, name)
            for line in caddyfile.splitlines():
                if line.strip().startswith("respond "):
                    lowered = line.lower()
                    self.assertNotIn("iroh", lowered, name)
                    self.assertNotIn("meshdesk", lowered, name)

        ip_acme = (RELAY_DIR / "Caddyfile.ip-acme").read_text(encoding="utf-8")
        self.assertIn("profile shortlived", ip_acme)

        private_ca = (RELAY_DIR / "Caddyfile.private-ca").read_text(encoding="utf-8")
        self.assertIn("tls /etc/caddy/certs/server.crt /etc/caddy/certs/server.key", private_ca)

    def test_gen_ip_ca_cert_script_has_ip_san_and_chain_verify(self) -> None:
        script = (RELAY_DIR / "gen_ip_ca_cert.sh").read_text(encoding="utf-8")
        self.assertIn("subjectAltName = IP:${PUBLIC_IP}", script)
        self.assertIn("openssl verify -CAfile", script)

    def test_standalone_compose_exposes_only_http_and_tls_ports_with_caddy_2_11(self) -> None:
        raw = (RELAY_DIR / "docker-compose.yml").read_text(encoding="utf-8")
        non_comment = "\n".join(
            line for line in raw.splitlines() if not line.lstrip().startswith("#")
        )
        self.assertIn('"${RELAY_HTTP_PORT:-80}:80"', non_comment)
        self.assertIn('"${RELAY_TLS_PORT:-443}:443"', non_comment)
        self.assertIn("caddy:2.11-alpine", non_comment)
        self.assertIn("RELAY_TLS_MODE", non_comment)
        self.assertIn("./certs:/etc/caddy/certs:ro", non_comment)
        self.assertNotIn("8080", non_comment)
        self.assertNotIn("7842", non_comment)
        self.assertNotIn('"3340:3340"', non_comment)
        self.assertNotIn("admin_server", non_comment)
        self.assertNotIn("python3", non_comment)


if __name__ == "__main__":
    unittest.main()
