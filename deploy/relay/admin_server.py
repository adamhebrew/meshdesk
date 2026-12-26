#!/usr/bin/env python3
"""
meshdesk-relay B/S Web Management Console & Process Supervisor
Pure Python 3 stdlib (zero external dependencies).
"""

import collections
import hmac
import http.client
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

try:
    import tomllib  # Python 3.11+
except ImportError:  # pragma: no cover
    tomllib = None

SCHEME_HTTPS = "https"
SCHEME_HTTP = "http"

LEGACY_CONFIG_PATH = Path("/app/relay.toml")
DEFAULT_PERSISTENT_CONFIG_PATH = Path("/app/data/relay.toml")
DEFAULT_LOG_PATH = "/app/data/relay.log"


def resolve_config_path(
    env_path: str | None = None,
    legacy_path: Path = LEGACY_CONFIG_PATH,
    persistent_path: Path = DEFAULT_PERSISTENT_CONFIG_PATH,
) -> Path:
    """Resolve relay.toml path with backward compatibility:
    1. Explicit RELAY_CONFIG_PATH wins.
    2. Existing legacy mount /app/relay.toml is preserved.
    3. Default to persistent volume /app/data/relay.toml.
    """
    explicit = (os.environ.get("RELAY_CONFIG_PATH", "") if env_path is None else env_path).strip()
    if explicit:
        return Path(explicit)
    if legacy_path.is_file():
        return legacy_path
    return persistent_path


CONFIG_PATH = resolve_config_path()
LOG_FILE_ENV = os.environ.get("RELAY_LOG_PATH", DEFAULT_LOG_PATH).strip()
LOG_FILE_PATH = Path(LOG_FILE_ENV) if LOG_FILE_ENV else None

RELAY_BIN = os.environ.get("RELAY_BIN", "/usr/local/bin/iroh-relay")
RELAY_MODE = os.environ.get("RELAY_MODE", "tls").strip().lower()
RELAY_DOMAIN = os.environ.get("RELAY_DOMAIN", "").strip()
RELAY_EMAIL = os.environ.get("RELAY_EMAIL", "admin@localhost").strip()
RELAY_PUBLIC_IP = os.environ.get("RELAY_PUBLIC_IP", "<YOUR_VPS_IP>").strip()
RELAY_DEV_PORT = 3340  # iroh-relay --dev 固定监听 [::]:3340
ADMIN_BIND = os.environ.get("RELAY_ADMIN_BIND", "0.0.0.0").strip() or "0.0.0.0"
ADMIN_PORT = int(os.environ.get("RELAY_ADMIN_PORT", "8080"))
ADMIN_TOKEN = os.environ.get("RELAY_ADMIN_TOKEN", "").strip() or secrets.token_urlsafe(18)
TOKIO_WORKERS = os.environ.get("TOKIO_WORKER_THREADS", "2").strip() or "2"
METRICS_HOST = "127.0.0.1"
METRICS_PORT = int(os.environ.get("RELAY_METRICS_PORT", "9090"))

# 严格资源上限：限制日志内存环、落盘日志轮转体积、并发 HTTP 线程、白名单长度、带宽范围与防爆破窗口
MAX_LOG_LINES = 200
MAX_LOG_LINE_CHARS = 512
MAX_LOG_FILE_BYTES = 2 * 1024 * 1024  # 单文件 2 MiB，配合 .1 备份总计 ≤4 MiB
MAX_HTTP_CONCURRENCY = 8
MAX_ALLOWLIST_ENTRIES = 256
MAX_RX_BPS = 100 * 1024 * 1024
MAX_RX_BURST = 200 * 1024 * 1024
MAX_REQUEST_BODY_BYTES = 256 * 1024

LOGIN_MAX_FAILURES = 5
LOGIN_WINDOW_SECS = 60.0
LOGIN_LOCKOUT_SECS = 60.0
LOGIN_MAX_TRACKED_IPS = 1024

BACKOFF_INITIAL_SECS = 1.0
BACKOFF_MAX_SECS = 30.0
STABLE_UPTIME_SECS = 30.0

PEER_ID_RE = re.compile(r"^[0-9a-fA-F]{64}$")
PROM_SAMPLE_RE = re.compile(r"^([a-zA-Z_:][a-zA-Z0-9_:]*)(?:\{[^}]*\})?\s+([-+]?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?)$")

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


def validate_peer_id(raw: object) -> str:
    """Validate and normalize an iroh EndpointId (64-char hex public key)."""
    peer_id = str(raw).strip()
    if not PEER_ID_RE.match(peer_id):
        raise ValueError(f"无效的节点 Endpoint ID（应为 64 位十六进制字符串）: {peer_id[:32]!r}")
    return peer_id.lower()


def _sanitize_toml_str(value: str) -> str:
    return value.replace("\\", "").replace('"', "").replace("\r", "").replace("\n", "").strip()


class RotatingLogFile:
    """Size-capped persistent log writer (current file + .1 backup) with tail preload."""

    def __init__(self, path: Path | None, max_bytes: int = MAX_LOG_FILE_BYTES) -> None:
        self.path = path
        self.max_bytes = max(1024, max_bytes)
        self._lock = threading.Lock()

    def load_tail(self, max_lines: int = MAX_LOG_LINES) -> list[str]:
        if self.path is None or not self.path.is_file():
            return []
        try:
            with open(self.path, "rb") as fh:
                fh.seek(0, os.SEEK_END)
                size = fh.tell()
                read_len = min(size, max_lines * (MAX_LOG_LINE_CHARS + 32))
                fh.seek(size - read_len)
                raw = fh.read(read_len).decode("utf-8", errors="replace")
            lines = [ln for ln in raw.splitlines() if ln.strip()]
            return lines[-max_lines:]
        except OSError:
            return []

    def append(self, entry: str) -> None:
        if self.path is None:
            return
        line_bytes = (entry + "\n").encode("utf-8", errors="replace")
        with self._lock:
            try:
                self.path.parent.mkdir(parents=True, exist_ok=True)
                if self.path.is_file() and self.path.stat().st_size + len(line_bytes) > self.max_bytes:
                    backup = self.path.with_name(self.path.name + ".1")
                    os.replace(self.path, backup)
                with open(self.path, "ab") as fh:
                    fh.write(line_bytes)
            except OSError:
                # 日志落盘失败不应阻塞中继主进程或管理台
                return


def parse_prometheus_metrics(text: str) -> dict:
    """Extract key counters/gauges from iroh-relay Prometheus /metrics text."""
    samples: dict[str, float] = {}
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        m = PROM_SAMPLE_RE.match(line)
        if not m:
            continue
        name, val_str = m.group(1), m.group(2)
        try:
            val = float(val_str)
        except ValueError:
            continue
        samples[name] = samples.get(name, 0.0) + val

    def pick_sum(keywords: tuple[str, ...]) -> int | None:
        matched = [v for k, v in samples.items() if any(kw in k for kw in keywords)]
        if not matched:
            return None
        return int(sum(matched))

    return {
        "available": bool(samples),
        "sample_count": len(samples),
        "bytes_sent": pick_sum(("bytes_sent", "tx_bytes")),
        "bytes_recv": pick_sum(("bytes_recv", "rx_bytes")),
        "packets_sent": pick_sum(("packets_sent", "send_packets")),
        "packets_dropped": pick_sum(("packets_dropped", "dropped")),
        "connections_accepted": pick_sum(("accepts", "connections_total", "clients_connected")),
        "connections_denied": pick_sum(("denied", "rejected", "access_denied")),
    }


def fetch_relay_metrics(host: str = METRICS_HOST, port: int = METRICS_PORT) -> dict:
    """Fetch loopback Prometheus metrics from iroh-relay without exposing port 9090."""
    if not is_tls_mode():
        return {"available": False, "sample_count": 0}
    conn = http.client.HTTPConnection(host, port, timeout=1.0)
    try:
        conn.request("GET", "/metrics")
        resp = conn.getresponse()
        body = resp.read(256 * 1024).decode("utf-8", errors="replace")
        if resp.status != 200:
            return {"available": False, "sample_count": 0}
        return parse_prometheus_metrics(body)
    except Exception:
        return {"available": False, "sample_count": 0}
    finally:
        conn.close()


def parse_relay_toml(config_path: Path | None = None) -> dict:
    """Parse key settings from relay.toml using stdlib tomllib with safe defaults."""
    target = config_path or CONFIG_PATH
    data = {
        "enable_quic_addr_discovery": True,
        "enable_metrics": True,
        "rx_bytes_per_second": 10485760,
        "rx_max_burst_bytes": 20971520,
        "allowlist": [],
    }
    env_allow = os.environ.get("RELAY_ALLOWLIST", "").strip()
    if env_allow:
        data["allowlist"] = [x.strip() for x in env_allow.split(",") if x.strip()]

    if not target.is_file():
        return data

    text = target.read_text(encoding="utf-8", errors="replace")
    if tomllib is not None:
        try:
            parsed = tomllib.loads(text)
            if "enable_quic_addr_discovery" in parsed:
                data["enable_quic_addr_discovery"] = bool(parsed["enable_quic_addr_discovery"])
            if "enable_metrics" in parsed:
                data["enable_metrics"] = bool(parsed["enable_metrics"])
            rx = parsed.get("limits", {}).get("client", {}).get("rx", {})
            if isinstance(rx, dict):
                if "bytes_per_second" in rx:
                    data["rx_bytes_per_second"] = int(rx["bytes_per_second"])
                if "max_burst_bytes" in rx:
                    data["rx_max_burst_bytes"] = int(rx["max_burst_bytes"])
            access = parsed.get("access", {})
            if isinstance(access, dict) and isinstance(access.get("allowlist"), list):
                data["allowlist"] = [str(x).strip() for x in access["allowlist"] if str(x).strip()]
            else:
                data["allowlist"] = []
            return data
        except Exception:
            pass

    m_quic = re.search(r"enable_quic_addr_discovery\s*=\s*(true|false)", text)
    if m_quic:
        data["enable_quic_addr_discovery"] = m_quic.group(1) == "true"

    m_metrics = re.search(r"enable_metrics\s*=\s*(true|false)", text)
    if m_metrics:
        data["enable_metrics"] = m_metrics.group(1) == "true"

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


def write_relay_toml(settings: dict, config_path: Path | None = None) -> str:
    """Validate, render, and atomically write relay.toml for TLS mode."""
    target = config_path or CONFIG_PATH
    quic = "true" if settings.get("enable_quic_addr_discovery", True) else "false"
    bps = max(65536, min(MAX_RX_BPS, int(settings.get("rx_bytes_per_second", 10485760))))
    burst = max(bps, min(MAX_RX_BURST, int(settings.get("rx_max_burst_bytes", 20971520))))

    raw_allowlist = settings.get("allowlist", [])
    if not isinstance(raw_allowlist, list):
        raise ValueError("allowlist 必须为字符串数组")

    seen: set[str] = set()
    allowlist: list[str] = []
    for item in raw_allowlist:
        if not str(item).strip():
            continue
        peer_id = validate_peer_id(item)
        if peer_id not in seen:
            seen.add(peer_id)
            allowlist.append(peer_id)
        if len(allowlist) >= MAX_ALLOWLIST_ENTRIES:
            break

    safe_domain = _sanitize_toml_str(RELAY_DOMAIN)
    safe_email = _sanitize_toml_str(RELAY_EMAIL)

    lines = [
        "enable_relay = true",
        f"enable_quic_addr_discovery = {quic}",
        'http_bind_addr = "[::]:8081"',
        "enable_metrics = true",
        f'metrics_bind_addr = "{METRICS_HOST}:{METRICS_PORT}"',
        "",
        "[tls]",
        f'hostname = "{safe_domain}"',
        'cert_mode = "LetsEncrypt"',
        'cert_dir = "/app/certs"',
        f'contact = "{safe_email}"',
        "prod_tls = true",
        'https_bind_addr = "[::]:8443"',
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
            lines.append(f'    "{peer_id}",')
        lines.append("]")

    rendered = "\n".join(lines) + "\n"
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = target.with_name(f".{target.name}.tmp.{os.getpid()}.{threading.get_ident()}")
    try:
        with open(tmp_path, "w", encoding="utf-8") as fh:
            fh.write(rendered)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_path, target)
    except Exception:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise
    return rendered


class LoginRateLimiter:
    """Thread-safe per-IP sliding-window brute-force limiter."""

    def __init__(
        self,
        max_failures: int = LOGIN_MAX_FAILURES,
        window_secs: float = LOGIN_WINDOW_SECS,
        lockout_secs: float = LOGIN_LOCKOUT_SECS,
        max_ips: int = LOGIN_MAX_TRACKED_IPS,
    ) -> None:
        self._lock = threading.Lock()
        self._max_failures = max_failures
        self._window_secs = window_secs
        self._lockout_secs = lockout_secs
        self._max_ips = max_ips
        self._failures: dict[str, list[float]] = {}
        self._locked_until: dict[str, float] = {}

    def _evict_if_needed(self, now: float) -> None:
        if len(self._failures) < self._max_ips and len(self._locked_until) < self._max_ips:
            return
        expired_locks = [ip for ip, until in self._locked_until.items() if until <= now]
        for ip in expired_locks:
            self._locked_until.pop(ip, None)
        cutoff = now - self._window_secs
        stale_ips = [ip for ip, ts_list in self._failures.items() if not ts_list or ts_list[-1] < cutoff]
        for ip in stale_ips:
            self._failures.pop(ip, None)
        if len(self._failures) >= self._max_ips:
            self._failures.clear()
        if len(self._locked_until) >= self._max_ips:
            self._locked_until.clear()

    def retry_after(self, ip: str, now: float | None = None) -> int:
        ts = time.monotonic() if now is None else now
        with self._lock:
            until = self._locked_until.get(ip, 0.0)
            if until > ts:
                return max(1, int(until - ts + 0.999))
            if ip in self._locked_until:
                self._locked_until.pop(ip, None)
            return 0

    def record_failure(self, ip: str, now: float | None = None) -> int:
        ts = time.monotonic() if now is None else now
        with self._lock:
            self._evict_if_needed(ts)
            cutoff = ts - self._window_secs
            entries = [t for t in self._failures.get(ip, []) if t >= cutoff]
            entries.append(ts)
            self._failures[ip] = entries
            if len(entries) >= self._max_failures:
                self._locked_until[ip] = ts + self._lockout_secs
                self._failures.pop(ip, None)
                return max(1, int(self._lockout_secs))
            return 0

    def record_success(self, ip: str) -> None:
        with self._lock:
            self._failures.pop(ip, None)
            self._locked_until.pop(ip, None)


class RelaySupervisor:
    def __init__(self, log_file: RotatingLogFile | None = None) -> None:
        self._lock = threading.Lock()
        self._proc: subprocess.Popen | None = None
        self._started_at: float = 0.0
        self._restarts: int = 0
        self._last_exit_code: int | None = None
        self._stop_event = threading.Event()
        self._log_file = log_file if log_file is not None else RotatingLogFile(LOG_FILE_PATH)
        self._logs: collections.deque[str] = collections.deque(
            self._log_file.load_tail(MAX_LOG_LINES),
            maxlen=MAX_LOG_LINES,
        )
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
        ts = time.strftime("%Y-%m-%d %H:%M:%S")
        clean = line.rstrip()
        if len(clean) > MAX_LOG_LINE_CHARS:
            clean = clean[:MAX_LOG_LINE_CHARS] + "…(已截断)"
        entry = f"[{ts}] {clean}"
        with self._lock:
            self._logs.append(entry)
        self._log_file.append(entry)
        sys.stdout.write(clean + "\n")
        sys.stdout.flush()

    def _build_cmd(self) -> list[str]:
        if is_tls_mode():
            return [RELAY_BIN, "--config-path", str(CONFIG_PATH)]
        return [RELAY_BIN, "--dev"]

    def _run_loop(self) -> None:
        child_env = {**os.environ, "TOKIO_WORKER_THREADS": TOKIO_WORKERS}
        backoff = BACKOFF_INITIAL_SECS
        while not self._stop_event.is_set():
            cmd = self._build_cmd()
            self._append_log(f"[supervisor] 启动中继进程 (TOKIO_WORKER_THREADS={TOKIO_WORKERS}): {' '.join(cmd)}")
            started_mono = time.monotonic()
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
                self._append_log(f"[supervisor] 启动失败: {exc}，{backoff:.0f} 秒后重试...")
                if self._stop_event.wait(backoff):
                    break
                backoff = min(BACKOFF_MAX_SECS, backoff * 2)
                continue

            with self._lock:
                self._proc = proc
                self._started_at = time.time()

            if proc.stdout is not None:
                for line in proc.stdout:
                    self._append_log(line)

            rc = proc.wait()
            alive_secs = time.monotonic() - started_mono
            if alive_secs >= STABLE_UPTIME_SECS:
                backoff = BACKOFF_INITIAL_SECS

            with self._lock:
                self._last_exit_code = rc
                if not self._stop_event.is_set():
                    self._restarts += 1

            if self._stop_event.is_set():
                break

            self._append_log(f"[supervisor] iroh-relay 退出 (code={rc})，{backoff:.0f} 秒后自动拉起...")
            if self._stop_event.wait(backoff):
                break
            backoff = min(BACKOFF_MAX_SECS, backoff * 2)

    def status(self, include_metrics: bool = True) -> dict:
        with self._lock:
            running = self._proc is not None and self._proc.poll() is None
            pid = self._proc.pid if running and self._proc else None
            uptime = int(time.time() - self._started_at) if running and self._started_at else 0
            restarts = self._restarts
            last_exit_code = self._last_exit_code

        cfg = parse_relay_toml()
        pub_url = published_relay_url()
        snippet = f'relay_url = "{pub_url}"'
        metrics = fetch_relay_metrics() if (include_metrics and running) else {"available": False, "sample_count": 0}
        return {
            "ok": True,
            "running": running,
            "pid": pid,
            "uptime_secs": uptime,
            "restarts": restarts,
            "last_exit_code": last_exit_code,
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
            "log_path": str(LOG_FILE_PATH) if LOG_FILE_PATH else "",
            "editable_config": is_tls_mode(),
            "meshdesk_toml_snippet": snippet,
            "allowlist": cfg["allowlist"],
            "enable_quic_addr_discovery": cfg["enable_quic_addr_discovery"],
            "rx_bytes_per_second": cfg["rx_bytes_per_second"],
            "rx_max_burst_bytes": cfg["rx_max_burst_bytes"],
            "metrics": metrics,
        }

    def logs(self) -> list[str]:
        with self._lock:
            return list(self._logs)


SUPERVISOR = RelaySupervisor()
RATE_LIMITER = LoginRateLimiter()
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

    def _client_ip(self) -> str:
        return self.client_address[0] if self.client_address else "unknown"

    def _send_security_headers(self) -> None:
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("X-Frame-Options", "DENY")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("Cache-Control", "no-store")

    def _send_json(self, code: int, payload: dict, extra_headers: dict[str, str] | None = None) -> None:
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self._send_security_headers()
        if extra_headers:
            for k, v in extra_headers.items():
                self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def _read_json(self) -> dict | None:
        raw_len = self.headers.get("Content-Length", "0").strip()
        try:
            length = int(raw_len)
        except ValueError:
            self._send_json(400, {"ok": False, "error": "无效的 Content-Length"})
            return None
        if length < 0:
            self._send_json(400, {"ok": False, "error": "无效的 Content-Length"})
            return None
        if length > MAX_REQUEST_BODY_BYTES:
            self._send_json(413, {"ok": False, "error": "请求体过大"})
            return None
        raw = self.rfile.read(length) if length > 0 else b"{}"
        try:
            parsed = json.loads(raw.decode("utf-8"))
        except Exception as exc:
            self._send_json(400, {"ok": False, "error": f"JSON 解析失败: {exc}"})
            return None
        if not isinstance(parsed, dict):
            self._send_json(400, {"ok": False, "error": "JSON 请求体必须为对象"})
            return None
        return parsed

    def _check_auth(self) -> bool:
        ip = self._client_ip()
        retry = RATE_LIMITER.retry_after(ip)
        if retry > 0:
            self._send_json(
                429,
                {"ok": False, "error": f"鉴权失败次数过多，请 {retry} 秒后再试"},
                {"Retry-After": str(retry)},
            )
            return False

        auth = self.headers.get("Authorization", "")
        token = auth[7:].strip() if auth.startswith("Bearer ") else ""
        if hmac.compare_digest(token, ADMIN_TOKEN):
            RATE_LIMITER.record_success(ip)
            return True

        locked = RATE_LIMITER.record_failure(ip)
        if locked > 0:
            self._send_json(
                429,
                {"ok": False, "error": f"鉴权失败次数过多，已锁定 {locked} 秒"},
                {"Retry-After": str(locked)},
            )
            return False
        self._send_json(401, {"ok": False, "error": "未授权：请先输入正确的管理口令"})
        return False

    def do_GET(self) -> None:
        path = self.path.split("?", 1)[0]
        if path in ("/", "/index.html"):
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(UI_HTML_BYTES)))
            self._send_security_headers()
            self.end_headers()
            self.wfile.write(UI_HTML_BYTES)
            return

        if path == "/api/health":
            st = SUPERVISOR.status(include_metrics=False)
            code = 200 if st["running"] else 503
            self._send_json(
                code,
                {
                    "ok": st["running"],
                    "running": st["running"],
                    "mode": st["mode"],
                    "restarts": st["restarts"],
                },
            )
            return

        if not self._check_auth():
            return

        if path == "/api/status":
            self._send_json(200, SUPERVISOR.status(include_metrics=True))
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
            ip = self._client_ip()
            retry = RATE_LIMITER.retry_after(ip)
            if retry > 0:
                self._send_json(
                    429,
                    {"ok": False, "error": f"登录失败次数过多，请 {retry} 秒后再试"},
                    {"Retry-After": str(retry)},
                )
                return

            body = self._read_json()
            if body is None:
                return
            token = str(body.get("token", "")).strip()
            if hmac.compare_digest(token, ADMIN_TOKEN):
                RATE_LIMITER.record_success(ip)
                self._send_json(200, {"ok": True, "message": "登录成功"})
            else:
                locked = RATE_LIMITER.record_failure(ip)
                if locked > 0:
                    self._send_json(
                        429,
                        {"ok": False, "error": f"登录失败次数过多，已锁定 {locked} 秒"},
                        {"Retry-After": str(locked)},
                    )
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
                        "message": "配置已写入持久化 relay.toml 并自动重启中继生效！",
                        "toml": rendered,
                        "status": SUPERVISOR.status(include_metrics=False),
                    },
                )
            except ValueError as exc:
                self._send_json(400, {"ok": False, "error": str(exc)})
            except Exception as exc:
                self._send_json(500, {"ok": False, "error": f"保存配置失败: {exc}"})
        else:
            self._send_json(404, {"ok": False, "error": "接口不存在"})


def run_healthcheck() -> int:
    """Built-in healthcheck subcommand for Docker HEALTHCHECK (zero curl dependency)."""
    if os.environ.get("RELAY_ADMIN_ENABLE", "true").strip().lower() != "true":
        return 0
    host = "127.0.0.1" if ADMIN_BIND in ("0.0.0.0", "::", "") else ADMIN_BIND
    conn = http.client.HTTPConnection(host, ADMIN_PORT, timeout=3)
    try:
        conn.request("GET", "/api/health")
        resp = conn.getresponse()
        resp.read()
        return 0 if resp.status == 200 else 1
    except Exception:
        return 1
    finally:
        conn.close()


def main() -> None:
    if len(sys.argv) > 1 and sys.argv[1] == "--healthcheck":
        sys.exit(run_healthcheck())

    SUPERVISOR.start()
    server = BoundedThreadingHTTPServer((ADMIN_BIND, ADMIN_PORT), AdminHandler)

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
