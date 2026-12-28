"""纯中继与 443 隐蔽反代配置安全基线测试（供 CI relay-check 自动校验）。"""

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
        # 默认动态配置写入 tmpfs /tmp/relay.toml，避免宿主机 ./data 绑定挂载权限冲突
        self.assertIn('CONFIG_PATH="/tmp/relay.toml"', script)

    def test_caddyfile_stealth_and_ws_only_routing(self) -> None:
        caddyfile = (RELAY_DIR / "Caddyfile").read_text(encoding="utf-8")
        self.assertIn("admin off", caddyfile)
        self.assertIn("-Server", caddyfile)
        self.assertIn("path /relay", caddyfile)
        self.assertIn("header Upgrade websocket", caddyfile)
        self.assertIn("reverse_proxy meshdesk-relay:3340", caddyfile)
        # 公网必须关闭 /ping 与 /generate_204 探针路由，防止 NGFW 主动探测聚类
        non_comment = "\n".join(
            line for line in caddyfile.splitlines() if not line.lstrip().startswith("#")
        )
        self.assertNotIn("/ping", non_comment)
        self.assertNotIn("/generate_204", non_comment)
        # 伪装响应体中禁止泄漏 iroh / meshdesk 关键字
        for line in caddyfile.splitlines():
            if line.strip().startswith("respond "):
                lowered = line.lower()
                self.assertNotIn("iroh", lowered)
                self.assertNotIn("meshdesk", lowered)

    def test_standalone_compose_exposes_only_tcp_80_and_443(self) -> None:
        raw = (RELAY_DIR / "docker-compose.yml").read_text(encoding="utf-8")
        non_comment = "\n".join(
            line for line in raw.splitlines() if not line.lstrip().startswith("#")
        )
        self.assertIn('"80:80"', non_comment)
        self.assertIn('"443:443"', non_comment)
        self.assertNotIn("8080", non_comment)
        self.assertNotIn("7842", non_comment)
        self.assertNotIn('"3340:3340"', non_comment)
        self.assertNotIn("admin_server", non_comment)
        self.assertNotIn("python3", non_comment)


if __name__ == "__main__":
    unittest.main()
