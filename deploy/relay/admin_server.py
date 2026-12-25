#!/usr/bin/env python3
"""
meshdesk-relay B/S Web Management Console & Process Supervisor
Pure Python 3 stdlib (zero external dependencies).
"""

import collections
import hmac
import json
import os
import re
import secrets
import signal
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

SCHEME_HTTPS = "https"
SCHEME_HTTP = "http"

CONFIG_PATH = Path(os.environ.get("RELAY_CONFIG_PATH", "/app/relay.toml"))
RELAY_BIN = os.environ.get("RELAY_BIN", "/usr/local/bin/iroh-relay")
RELAY_MODE = os.environ.get("RELAY_MODE", "tls").strip().lower()
RELAY_DOMAIN = os.environ.get("RELAY_DOMAIN", "").strip()
RELAY_EMAIL = os.environ.get("RELAY_EMAIL", "admin@localhost").strip()
RELAY_PUBLIC_IP = os.environ.get("RELAY_PUBLIC_IP", "<YOUR_VPS_IP>").strip()
RELAY_DEV_PORT = int(os.environ.get("RELAY_DEV_PORT", "3340"))
ADMIN_PORT = int(os.environ.get("RELAY_ADMIN_PORT", "8080"))
ADMIN_TOKEN = os.environ.get("RELAY_ADMIN_TOKEN", "").strip() or secrets.token_urlsafe(18)
TOKIO_WORKERS = os.environ.get("TOKIO_WORKER_THREADS", "2").strip() or "2"

# 严格资源上限：限制日志内存环、并发 HTTP 线程、白名单长度与带宽配置范围
MAX_LOG_LINES = 200
MAX_LOG_LINE_CHARS = 512
MAX_HTTP_CONCURRENCY = 8
MAX_ALLOWLIST_ENTRIES = 256
MAX_RX_BPS = 100 * 1024 * 1024
MAX_RX_BURST = 200 * 1024 * 1024

UI_CANDIDATES = [
    Path("/app/admin_ui/index.html"),
    Path(__file__).resolve().parent / "admin_ui" / "index.html",
]


def load_ui_html() -> bytes:
    for p in UI_CANDIDATES:
        if p.is_file():
            return p.read_bytes()
    return b"<h1>meshdesk-relay admin UI missing</h1>"


def is_tls_mode() -> bool:
    return RELAY_MODE == "tls" and bool(RELAY_DOMAIN)


def published_relay_url() -> str:
    if is_tls_mode():
        return f"{SCHEME_HTTPS}://{RELAY_DOMAIN}"
    return f"{SCHEME_HTTP}://{RELAY_PUBLIC_IP}:{RELAY_DEV_PORT}"


def parse_relay_toml() -> dict:
    """Parse key settings from relay.toml with safe defaults."""
    data = {
        "enable_quic_addr_discovery": True,
        "rx_bytes_per_second": 10485760,
        "rx_max_burst_bytes": 20971520,
        "allowlist": [],
    }
    env_allow = os.environ.get("RELAY_ALLOWLIST", "").strip()
    if env_allow:
        data["allowlist"] = [x.strip() for x in env_allow.split(",") if x.strip()]

    if not CONFIG_PATH.is_file():
        return data

    text = CONFIG_PATH.read_text(encoding="utf-8", errors="replace")
    m_quic = re.search(r"enable_quic_addr_discovery\s*=\s*(true|false)", text)
    if m_quic:
        data["enable_quic_addr_discovery"] = m_quic.group(1) == "true"

    m_bps = re.search(r"bytes_per_second\s*=\s*(\d+)", text)
    if m_bps:
        data["rx_bytes_per_second"] = int(m_bps.group(1))

    m_burst = re.search(r"max_burst_bytes\s*=\s*(\d+)", text)
    if m_burst:
        data["rx_max_burst_bytes"] = int(m_burst.group(1))

    m_allow = re.search(r"allowlist\s*=\s*\[(.*?)\]", text, re.S)
    if m_allow:
        data["allowlist"] = re.findall(r'"([^"]+)"', m_allow.group(1))
    else:
        data["allowlist"] = []

    return data


def write_relay_toml(settings: dict) -> str:
    """Render and write relay.toml for TLS mode."""
    quic = "true" if settings.get("enable_quic_addr_discovery", True) else "false"
    bps = max(65536, min(MAX_RX_BPS, int(settings.get("rx_bytes_per_second", 10485760))))
    burst = max(bps, min(MAX_RX_BURST, int(settings.get("rx_max_burst_bytes", 20971520))))
    allowlist = [
        str(x).strip()[:128]
        for x in settings.get("allowlist", [])
        if str(x).strip()
    ][:MAX_ALLOWLIST_ENTRIES]

    lines = [
        "enable_relay = true",
        f"enable_quic_addr_discovery = {quic}",
        'http_bind_addr = "[::]:80"',
        "enable_metrics = false",
        "",
        "[tls]",
        f'hostname = "{RELAY_DOMAIN}"',
        'cert_mode = "LetsEncrypt"',
        'cert_dir = "/app/certs"',
        f'contact = "{RELAY_EMAIL}"',
        "prod_tls = true",
        'https_bind_addr = "[::]:443"',
        'quic_bind_addr = "[::]:7842"',
        "",
        "[limits.client.rx]",
        f"bytes_per_second = {bps}",
        f"max_burst_bytes = {burst}",
    ]

    if allowlist:
        lines.append("")
        lines.append("[access]")
        lines.append("allowlist = [")
        for peer_id in allowlist:
            safe_id = peer_id.replace('"', "").replace("\n", "")
            lines.append(f'    "{safe_id}",')
        lines.append("]")

    rendered = "\n".join(lines) + "\n"
    CONFIG_PATH.parent.mkdir(parents=True, exist_ok=True)
    CONFIG_PATH.write_text(rendered, encoding="utf-8")
    return rendered


class RelaySupervisor:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._proc: subprocess.Popen | None = None
        self._started_at: float = 0.0
        self._restarts: int = 0
        self._stop_event = threading.Event()
        self._logs: collections.deque[str] = collections.deque(maxlen=MAX_LOG_LINES)
        self._thread = threading.Thread(target=self._run_loop, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._stop_event.set()
        with self._lock:
            if self._proc and self._proc.poll() is None:
                self._proc.terminate()
                try:
                    self._proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    self._proc.kill()

    def restart(self) -> None:
        self._append_log("[supervisor] 正在重启 iroh-relay 进程...")
        with self._lock:
            if self._proc and self._proc.poll() is None:
                self._proc.terminate()

    def _append_log(self, line: str) -> None:
        ts = time.strftime("%H:%M:%S")
        clean = line.rstrip()
        if len(clean) > MAX_LOG_LINE_CHARS:
            clean = clean[:MAX_LOG_LINE_CHARS] + "…(已截断)"
        entry = f"[{ts}] {clean}"
        with self._lock:
            self._logs.append(entry)
        sys.stdout.write(clean + "\n")
        sys.stdout.flush()

    def _build_cmd(self) -> list[str]:
        if is_tls_mode():
            return [RELAY_BIN, "--config-path", str(CONFIG_PATH)]
        return [RELAY_BIN, "--dev"]

    def _run_loop(self) -> None:
        child_env = {**os.environ, "TOKIO_WORKER_THREADS": TOKIO_WORKERS}
        while not self._stop_event.is_set():
            cmd = self._build_cmd()
            self._append_log(f"[supervisor] 启动中继进程 (TOKIO_WORKER_THREADS={TOKIO_WORKERS}): {' '.join(cmd)}")
            try:
                proc = subprocess.Popen(
                    cmd,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    bufsize=1,
                    env=child_env,
                )
            except Exception as exc:
                self._append_log(f"[supervisor] 启动失败: {exc}")
                time.sleep(3)
                continue

            with self._lock:
                self._proc = proc
                self._started_at = time.time()

            if proc.stdout is not None:
                for line in proc.stdout:
                    self._append_log(line)

            rc = proc.wait()
            if self._stop_event.is_set():
                break

            with self._lock:
                self._restarts += 1
            self._append_log(f"[supervisor] iroh-relay 退出 (code={rc})，1 秒后自动拉起...")
            time.sleep(1)

    def status(self) -> dict:
        with self._lock:
            running = self._proc is not None and self._proc.poll() is None
            pid = self._proc.pid if running and self._proc else None
            uptime = int(time.time() - self._started_at) if running and self._started_at else 0
            restarts = self._restarts

        cfg = parse_relay_toml()
        pub_url = published_relay_url()
        snippet = f'relay_url = "{pub_url}"'
        return {
            "ok": True,
            "running": running,
            "pid": pid,
            "uptime_secs": uptime,
            "restarts": restarts,
            "mode": "tls" if is_tls_mode() else "dev",
            "mode_desc": (
                "TLS 生产模式 (443 HTTPS + 7842/udp QUIC)"
                if is_tls_mode()
                else f"无域名开发模式 (HTTP :{RELAY_DEV_PORT})"
            ),
            "domain": RELAY_DOMAIN,
            "public_ip": RELAY_PUBLIC_IP,
            "dev_port": RELAY_DEV_PORT,
            "admin_port": ADMIN_PORT,
            "published_url": pub_url,
            "config_path": str(CONFIG_PATH),
            "editable_config": is_tls_mode(),
            "meshdesk_toml_snippet": snippet,
            "allowlist": cfg["allowlist"],
            "enable_quic_addr_discovery": cfg["enable_quic_addr_discovery"],
            "rx_bytes_per_second": cfg["rx_bytes_per_second"],
            "rx_max_burst_bytes": cfg["rx_max_burst_bytes"],
        }

    def logs(self) -> list[str]:
        with self._lock:
            return list(self._logs)


SUPERVISOR = RelaySupervisor()
UI_HTML_BYTES = load_ui_html()


class BoundedThreadingHTTPServer(ThreadingHTTPServer):
    """限制并发 HTTP 工作线程数，防止突发请求导致线程与内存膨胀。"""

    daemon_threads = True
    allow_reuse_address = True
    request_queue_size = 16

    def __init__(self, server_address, RequestHandlerClass, max_workers: int = MAX_HTTP_CONCURRENCY):
        self._sem = threading.Semaphore(max_workers)
        super().__init__(server_address, RequestHandlerClass)

    def process_request(self, request, client_address) -> None:
        if not self._sem.acquire(timeout=2.0):
            try:
                request.sendall(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            except OSError:
                pass
            self.shutdown_request(request)
            return
        super().process_request(request, client_address)

    def process_request_thread(self, request, client_address) -> None:
        try:
            super().process_request_thread(request, client_address)
        finally:
            self._sem.release()


class AdminHandler(BaseHTTPRequestHandler):
    server_version = "meshdesk-relay-admin/0.1.0"

    def setup(self) -> None:
        super().setup()
        self.connection.settimeout(15.0)

    def log_message(self, format: str, *args) -> None:
        return

    def _send_json(self, code: int, payload: dict) -> None:
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def _read_json(self) -> dict | None:
        length = int(self.headers.get("Content-Length", "0"))
        if length > 256 * 1024:
            self._send_json(413, {"ok": False, "error": "请求体过大"})
            return None
        raw = self.rfile.read(length) if length > 0 else b"{}"
        try:
            return json.loads(raw.decode("utf-8"))
        except Exception as exc:
            self._send_json(400, {"ok": False, "error": f"JSON 解析失败: {exc}"})
            return None

    def _check_auth(self) -> bool:
        auth = self.headers.get("Authorization", "")
        token = auth[7:].strip() if auth.startswith("Bearer ") else ""
        if hmac.compare_digest(token, ADMIN_TOKEN):
            return True
        self._send_json(401, {"ok": False, "error": "未授权：请先输入正确的管理口令"})
        return False

    def do_GET(self) -> None:
        path = self.path.split("?", 1)[0]
        if path in ("/", "/index.html"):
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(UI_HTML_BYTES)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(UI_HTML_BYTES)
            return

        if path == "/api/health":
            st = SUPERVISOR.status()
            self._send_json(200, {"ok": True, "running": st["running"], "mode": st["mode"]})
            return

        if not self._check_auth():
            return

        if path == "/api/status":
            self._send_json(200, SUPERVISOR.status())
        elif path == "/api/logs":
            self._send_json(200, {"ok": True, "lines": SUPERVISOR.logs()})
        elif path == "/api/toml":
            content = (
                CONFIG_PATH.read_text(encoding="utf-8", errors="replace")[:65536]
                if CONFIG_PATH.is_file()
                else "# 当前为开发模式 (--dev)，未启用 relay.toml"
            )
            self._send_json(200, {"ok": True, "path": str(CONFIG_PATH), "content": content})
        else:
            self._send_json(404, {"ok": False, "error": "接口不存在"})

    def do_POST(self) -> None:
        path = self.path.split("?", 1)[0]
        if path == "/api/login":
            body = self._read_json()
            if body is None:
                return
            token = str(body.get("token", "")).strip()
            if hmac.compare_digest(token, ADMIN_TOKEN):
                self._send_json(200, {"ok": True, "message": "登录成功"})
            else:
                self._send_json(401, {"ok": False, "error": "管理口令错误"})
            return

        if not self._check_auth():
            return

        if path == "/api/restart":
            SUPERVISOR.restart()
            self._send_json(200, {"ok": True, "message": "已触发 iroh-relay 平滑重启"})
        elif path == "/api/config":
            if not is_tls_mode():
                self._send_json(
                    400,
                    {
                        "ok": False,
                        "error": "当前为无域名开发模式 (--dev)，请切换为 RELAY_MODE=tls 并配置 RELAY_DOMAIN 后支持在线保存 relay.toml",
                    },
                )
                return
            body = self._read_json()
            if body is None:
                return
            try:
                rendered = write_relay_toml(body)
                SUPERVISOR.restart()
                self._send_json(
                    200,
                    {
                        "ok": True,
                        "message": "配置已写入 relay.toml 并自动重启中继生效！",
                        "toml": rendered,
                        "status": SUPERVISOR.status(),
                    },
                )
            except Exception as exc:
                self._send_json(500, {"ok": False, "error": f"保存配置失败: {exc}"})
        else:
            self._send_json(404, {"ok": False, "error": "接口不存在"})


def main() -> None:
    SUPERVISOR.start()
    server = BoundedThreadingHTTPServer(("0.0.0.0", ADMIN_PORT), AdminHandler)

    def handle_sig(signum, frame):
        SUPERVISOR.stop()
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, handle_sig)
    signal.signal(signal.SIGINT, handle_sig)

    try:
        server.serve_forever()
    finally:
        SUPERVISOR.stop()
        server.server_close()


if __name__ == "__main__":
    main()
