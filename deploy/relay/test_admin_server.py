#!/usr/bin/env python3
"""Unit tests for meshdesk-relay admin_server.py (stdlib unittest only, no sockets required)."""

import email.message
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

RELAY_DIR = Path(__file__).resolve().parent
if str(RELAY_DIR) not in sys.path:
    sys.path.insert(0, str(RELAY_DIR))

import admin_server


def _invoke_handler(
    method: str,
    path: str,
    body: bytes = b"",
    headers: dict[str, str] | None = None,
    client_ip: str = "127.0.0.1",
) -> tuple[int, dict[str, str], bytes]:
    """Invoke AdminHandler.do_GET/do_POST in-memory without binding a TCP socket."""
    handler = admin_server.AdminHandler.__new__(admin_server.AdminHandler)
    handler.path = path
    handler.command = method
    handler.request_version = "HTTP/1.1"
    handler.client_address = (client_ip, 54321)
    handler.rfile = io.BytesIO(body)
    handler.wfile = io.BytesIO()

    msg = email.message.Message()
    hdrs = dict(headers or {})
    if body and "Content-Length" not in hdrs:
        hdrs["Content-Length"] = str(len(body))
    for k, v in hdrs.items():
        msg[k] = v
    handler.headers = msg

    status_code = 0
    resp_headers: dict[str, str] = {}

    def fake_send_response(code: int, message=None) -> None:
        nonlocal status_code
        status_code = code

    def fake_send_header(key: str, val: str) -> None:
        resp_headers[key] = val

    def fake_end_headers() -> None:
        return None

    handler.send_response = fake_send_response
    handler.send_header = fake_send_header
    handler.end_headers = fake_end_headers

    if method == "GET":
        handler.do_GET()
    elif method == "POST":
        handler.do_POST()
    else:
        raise ValueError(f"Unsupported method: {method}")

    return status_code, resp_headers, handler.wfile.getvalue()


class TestRelayConfigAndValidation(unittest.TestCase):
    def test_resolve_config_path_precedence_and_legacy_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            legacy = Path(tmp) / "legacy.toml"
            persistent = Path(tmp) / "data" / "relay.toml"
            explicit = str(Path(tmp) / "custom.toml")

            # Explicit env wins over everything
            self.assertEqual(
                admin_server.resolve_config_path(explicit, legacy, persistent),
                Path(explicit),
            )
            # Defaults to persistent volume when legacy file does not exist
            self.assertEqual(
                admin_server.resolve_config_path("", legacy, persistent),
                persistent,
            )
            # Preserves existing legacy mount for backward compatibility
            legacy.write_text("enable_relay = true\n", encoding="utf-8")
            self.assertEqual(
                admin_server.resolve_config_path("", legacy, persistent),
                legacy,
            )

    def test_validate_peer_id_normalizes_hex_and_rejects_invalid(self) -> None:
        upper = "A" * 64
        self.assertEqual(admin_server.validate_peer_id(f"  {upper}  "), "a" * 64)

        for bad in ["", "not-a-peer", "g" * 64, "a" * 63, 'abc"\n[tls]']:
            with self.assertRaises(ValueError):
                admin_server.validate_peer_id(bad)

    def test_write_and_parse_relay_toml_roundtrip_and_metrics(self) -> None:
        peer_a = "0123456789abcdef" * 4
        peer_b = "fedcba9876543210" * 4

        with tempfile.TemporaryDirectory() as tmp:
            cfg_path = Path(tmp) / "relay.toml"
            with (
                mock.patch.object(admin_server, "RELAY_DOMAIN", "relay.local"),
                mock.patch.object(admin_server, "RELAY_EMAIL", "ops@relay.local"),
            ):
                rendered = admin_server.write_relay_toml(
                    {
                        "enable_quic_addr_discovery": False,
                        "rx_bytes_per_second": 999_999_999,
                        "rx_max_burst_bytes": 1,
                        "allowlist": [peer_a.upper(), peer_a, peer_b, "  "],
                    },
                    config_path=cfg_path,
                )

            self.assertIn('hostname = "relay.local"', rendered)
            self.assertIn("enable_metrics = true", rendered)
            self.assertIn('metrics_bind_addr = "127.0.0.1:9090"', rendered)
            self.assertEqual([p.name for p in Path(tmp).iterdir()], ["relay.toml"])

            parsed = admin_server.parse_relay_toml(config_path=cfg_path)
            self.assertFalse(parsed["enable_quic_addr_discovery"])
            self.assertTrue(parsed["enable_metrics"])
            self.assertEqual(parsed["rx_bytes_per_second"], admin_server.MAX_RX_BPS)
            self.assertEqual(parsed["rx_max_burst_bytes"], admin_server.MAX_RX_BPS)
            self.assertEqual(parsed["allowlist"], [peer_a, peer_b])


class TestRotatingLogAndMetrics(unittest.TestCase):
    def test_rotating_log_file_rotates_and_reloads_tail(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            log_path = Path(tmp) / "relay.log"
            writer = admin_server.RotatingLogFile(log_path, max_bytes=1024)
            for i in range(60):
                writer.append(f"[2026-12-26 10:00:{i:02d}] line-{i}-" + ("x" * 24))

            backup_path = Path(tmp) / "relay.log.1"
            self.assertTrue(log_path.is_file())
            self.assertTrue(backup_path.is_file())
            self.assertLessEqual(log_path.stat().st_size, 1024)

            reloaded = writer.load_tail(max_lines=5)
            self.assertEqual(len(reloaded), 5)
            self.assertIn("line-59-", reloaded[-1])

    def test_parse_prometheus_metrics_extracts_counters(self) -> None:
        sample = """
# HELP relay_bytes_sent Total bytes sent
# TYPE relay_bytes_sent counter
relay_bytes_sent{region="cn"} 1048576
relay_bytes_recv 2097152
relay_accepts_total 12
relay_access_denied_total 3
relay_packets_dropped_total 1
"""
        parsed = admin_server.parse_prometheus_metrics(sample)
        self.assertTrue(parsed["available"])
        self.assertEqual(parsed["sample_count"], 5)
        self.assertEqual(parsed["bytes_sent"], 1048576)
        self.assertEqual(parsed["bytes_recv"], 2097152)
        self.assertEqual(parsed["connections_accepted"], 12)
        self.assertEqual(parsed["connections_denied"], 3)
        self.assertEqual(parsed["packets_dropped"], 1)

        empty = admin_server.parse_prometheus_metrics("# only comments\n")
        self.assertFalse(empty["available"])


class TestLoginRateLimiter(unittest.TestCase):
    def test_locks_after_threshold_and_resets_on_success(self) -> None:
        limiter = admin_server.LoginRateLimiter(max_failures=3, window_secs=60.0, lockout_secs=30.0)
        self.assertEqual(limiter.retry_after("10.0.0.1", now=100.0), 0)
        self.assertEqual(limiter.record_failure("10.0.0.1", now=100.0), 0)
        self.assertEqual(limiter.record_failure("10.0.0.1", now=101.0), 0)
        locked = limiter.record_failure("10.0.0.1", now=102.0)
        self.assertEqual(locked, 30)
        self.assertGreater(limiter.retry_after("10.0.0.1", now=110.0), 0)
        self.assertEqual(limiter.retry_after("10.0.0.1", now=133.0), 0)

        limiter.record_failure("10.0.0.2", now=200.0)
        limiter.record_success("10.0.0.2")
        self.assertEqual(limiter.retry_after("10.0.0.2", now=201.0), 0)


class TestAdminHttpEndpoints(unittest.TestCase):
    def setUp(self) -> None:
        self._orig_token = admin_server.ADMIN_TOKEN
        self._orig_limiter = admin_server.RATE_LIMITER
        admin_server.ADMIN_TOKEN = "test-secret-token"
        admin_server.RATE_LIMITER = admin_server.LoginRateLimiter(
            max_failures=2, window_secs=60.0, lockout_secs=60.0
        )

    def tearDown(self) -> None:
        admin_server.ADMIN_TOKEN = self._orig_token
        admin_server.RATE_LIMITER = self._orig_limiter

    def test_health_returns_503_when_stopped_and_200_when_running(self) -> None:
        with mock.patch.object(
            admin_server.SUPERVISOR,
            "status",
            return_value={"running": False, "mode": "tls", "restarts": 1},
        ):
            status, headers, raw = _invoke_handler("GET", "/api/health")
            self.assertEqual(status, 503)
            self.assertEqual(headers.get("X-Content-Type-Options"), "nosniff")
            self.assertEqual(headers.get("X-Frame-Options"), "DENY")
            self.assertFalse(json.loads(raw)["ok"])

        with mock.patch.object(
            admin_server.SUPERVISOR,
            "status",
            return_value={"running": True, "mode": "tls", "restarts": 0},
        ):
            status, _, raw = _invoke_handler("GET", "/api/health")
            self.assertEqual(status, 200)
            self.assertTrue(json.loads(raw)["ok"])

    def test_login_rate_limiting_and_invalid_content_length(self) -> None:
        status, _, _ = _invoke_handler(
            "POST", "/api/login", body=b"{}", headers={"Content-Length": "abc"}
        )
        self.assertEqual(status, 400)

        bad_body = json.dumps({"token": "wrong"}).encode("utf-8")
        status, _, _ = _invoke_handler(
            "POST", "/api/login", body=bad_body, headers={"Content-Type": "application/json"}
        )
        self.assertEqual(status, 401)

        status, headers, _ = _invoke_handler(
            "POST", "/api/login", body=bad_body, headers={"Content-Type": "application/json"}
        )
        self.assertEqual(status, 429)
        self.assertIn("Retry-After", headers)

        good_body = json.dumps({"token": "test-secret-token"}).encode("utf-8")
        status, _, raw = _invoke_handler(
            "POST",
            "/api/login",
            body=good_body,
            headers={"Content-Type": "application/json"},
            client_ip="127.0.0.2",
        )
        self.assertEqual(status, 200)
        self.assertTrue(json.loads(raw)["ok"])


if __name__ == "__main__":
    unittest.main()
