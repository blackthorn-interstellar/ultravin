#!/usr/bin/env python3
"""Host-side auth-injecting and budget-enforcing reverse proxy for `agy`.

The real `GEMINI_API_KEY` stays strictly in this host process's memory and is
never placed in the agent container's environment, filesystem, or `/proc`.
The container only sees `GEMINI_API_KEY=proxy-placeholder` and
`GOOGLE_GEMINI_BASE_URL=http://<gateway>:<port>`.
"""

from __future__ import annotations

import contextlib
import http.client
import json
import os
import re
import signal
import ssl
import sys
import threading
import urllib.parse
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, cast

ALLOWED_ACTIONS = frozenset({"generateContent", "streamGenerateContent", "countTokens"})
_ALLOWED_ALT = {"sse": "sse", "json": "json"}
_POST_RE = re.compile(r"^/(?:v1|v1beta)/models/([^/:]+):([A-Za-z]+)$")
_USAGE_RE = re.compile(rb'"usageMetadata"\s*:\s*')
_STRIP_REQUEST_HEADERS = frozenset(
    {
        "host",
        "x-goog-api-key",
        "authorization",
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailers",
        "transfer-encoding",
        "upgrade",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
        "content-length",
    }
)
_STRIP_RESPONSE_HEADERS = frozenset(
    {
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailers",
        "transfer-encoding",
        "upgrade",
    }
)


class BudgetExceededError(RuntimeError):
    """Raised synchronously when a request would violate the per-job cap."""


def _has_traversal(raw_path: str) -> bool:
    lower = raw_path.lower()
    if ".." in raw_path or "\\" in raw_path:
        return True
    return any(tok in lower for tok in ("%2e", "%2f", "%5c", "%00"))


def validate_path(method: str, raw_path: str, allowed_model: str) -> tuple[bool, str]:
    """Validate HTTP method and path against the strict model allowlist."""
    if _has_traversal(raw_path):
        return False, "path traversal rejected"
    path = urllib.parse.urlsplit(raw_path).path
    if method == "GET":
        allowed_get = {
            "/v1/models",
            "/v1beta/models",
            f"/v1/models/{allowed_model}",
            f"/v1beta/models/{allowed_model}",
        }
        if path in allowed_get:
            return True, "models"
        return False, f"disallowed GET path: {path}"
    if method == "POST":
        match = _POST_RE.match(path)
        if not match:
            return False, f"disallowed POST path: {path}"
        model, action = match.groups()
        if model != allowed_model:
            return False, f"disallowed model: {model}"
        if action not in ALLOWED_ACTIONS:
            return False, f"disallowed action: {action}"
        return True, action
    return False, f"disallowed method: {method}"


def strip_key_query(raw_path: str) -> str:
    """Drop any client-supplied `key` query parameter from `raw_path`."""
    parts = urllib.parse.urlsplit(raw_path)
    if not parts.query:
        return parts.path
    kept = [(k, v) for k, v in urllib.parse.parse_qsl(parts.query, keep_blank_values=True) if k.lower() != "key"]
    query = urllib.parse.urlencode(kept)
    return urllib.parse.urlunsplit(("", "", parts.path, query, ""))


def _canonical_upstream_path(method: str, raw_path: str, allowed_model: str) -> str | None:
    """Map a validated client request target to a server-constructed path/query.

    Returns `None` if disallowed; otherwise returns a string built exclusively
    from static literals and `allowed_model` so no raw client bytes reach the
    upstream HTTP request target.
    """
    if _has_traversal(raw_path):
        return None
    parts = urllib.parse.urlsplit(raw_path)
    if method == "GET":
        allowed_map = {
            "/v1/models": "/v1/models",
            "/v1beta/models": "/v1beta/models",
            f"/v1/models/{allowed_model}": f"/v1/models/{allowed_model}",
            f"/v1beta/models/{allowed_model}": f"/v1beta/models/{allowed_model}",
        }
    elif method == "POST":
        allowed_map = {
            f"/{ver}/models/{allowed_model}:{act}": f"/{ver}/models/{allowed_model}:{act}"
            for ver in ("v1", "v1beta")
            for act in ALLOWED_ACTIONS
        }
    else:
        return None
    clean_path = allowed_map.get(parts.path)
    if clean_path is None:
        return None
    alt_val: str | None = None
    for k, v in urllib.parse.parse_qsl(parts.query, keep_blank_values=True):
        if k.lower() == "key":
            continue
        if k == "alt":
            alt_val = _ALLOWED_ALT.get(v)
    return f"{clean_path}?alt={alt_val}" if alt_val is not None else clean_path


def extract_usage(payload: bytes) -> tuple[int, int]:
    """Return `(input_tokens, output_tokens)` from the last `usageMetadata` object.

    Handles both single JSON responses and SSE `streamGenerateContent` payloads.
    Output tokens include both `candidatesTokenCount` and `thoughtsTokenCount`.
    """
    decoder = json.JSONDecoder()
    last_in = 0
    last_out = 0
    for match in _USAGE_RE.finditer(payload):
        try:
            text = payload[match.end() :].decode("utf-8", errors="ignore")
            obj, _ = decoder.raw_decode(text)
        except (ValueError, UnicodeDecodeError):
            continue
        if not isinstance(obj, dict):
            continue
        prompt = int(obj.get("promptTokenCount") or 0)
        candidates = int(obj.get("candidatesTokenCount") or 0)
        thoughts = int(obj.get("thoughtsTokenCount") or 0)
        last_in = prompt
        last_out = candidates + thoughts
    return last_in, last_out


@dataclass
class ProxyConfig:
    upstream_api_key: str
    upstream_base_url: str = "https://generativelanguage.googleapis.com"
    allowed_model: str = "gemini-4-neon-medium"
    max_requests: int = 150
    max_usd: float = 5.0
    input_usd_per_m: float = 2.50
    output_usd_per_m: float = 15.00
    timeout_seconds: int = 300
    summary_path: str | None = None


@dataclass
class ProxyState:
    config: ProxyConfig
    lock: threading.Lock = field(default_factory=threading.Lock)
    requests: int = 0
    blocked_requests: int = 0
    input_tokens: int = 0
    output_tokens: int = 0
    estimated_usd: float = 0.0

    def reserve_request(self) -> None:
        with self.lock:
            if self.requests >= self.config.max_requests or self.estimated_usd >= self.config.max_usd:
                self.blocked_requests += 1
                msg = "per-job proxy budget exceeded"
                raise BudgetExceededError(msg)
            self.requests += 1

    def record_usage(self, input_tokens: int, output_tokens: int) -> None:
        if input_tokens == 0 and output_tokens == 0:
            return
        cost = (input_tokens * self.config.input_usd_per_m + output_tokens * self.config.output_usd_per_m) / 1_000_000.0
        with self.lock:
            self.input_tokens += input_tokens
            self.output_tokens += output_tokens
            self.estimated_usd += cost

    def snapshot(self) -> dict[str, Any]:
        with self.lock:
            return {
                "allowed_model": self.config.allowed_model,
                "requests": self.requests,
                "blocked_requests": self.blocked_requests,
                "input_tokens": self.input_tokens,
                "output_tokens": self.output_tokens,
                "estimated_usd": round(self.estimated_usd, 6),
                "max_requests": self.config.max_requests,
                "max_usd": self.config.max_usd,
            }

    def write_summary(self) -> None:
        if not self.config.summary_path:
            return
        path = Path(self.config.summary_path)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(self.snapshot(), indent=2, sort_keys=True) + "\n")


class _ProxyServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(self, server_address: tuple[str, int], state: ProxyState) -> None:
        self.state = state
        super().__init__(server_address, _ProxyHandler)


def _send_json_error(handler: BaseHTTPRequestHandler, status: int, message: str) -> None:
    body = json.dumps({"error": {"code": status, "message": message}}).encode("utf-8")
    handler.send_response(status)
    handler.send_header("Content-Type", "application/json")
    handler.send_header("Content-Length", str(len(body)))
    handler.end_headers()
    handler.wfile.write(body)


def _open_upstream(cfg: ProxyConfig) -> http.client.HTTPConnection:
    parts = urllib.parse.urlsplit(cfg.upstream_base_url)
    host = parts.hostname or ""
    if parts.scheme == "https":
        port = parts.port or 443
        # Explicit default TLS context enforces certificate and hostname
        # verification on Python 3.10+.
        # nosemgrep: httpsconnection-detected
        return http.client.HTTPSConnection(
            host,
            port,
            timeout=cfg.timeout_seconds,
            context=ssl.create_default_context(),
        )
    if parts.scheme == "http":
        port = parts.port or 80
        return http.client.HTTPConnection(host, port, timeout=cfg.timeout_seconds)
    msg = f"unsupported upstream scheme: {parts.scheme}"
    raise ValueError(msg)


def _prefix_path(base_url: str, target_path: str) -> str:
    base_path = urllib.parse.urlsplit(base_url).path.rstrip("/")
    return f"{base_path}{target_path}" if base_path else target_path


class _ProxyHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        return

    def do_GET(self) -> None:
        self._handle("GET")

    def do_POST(self) -> None:
        self._handle("POST")

    def do_PUT(self) -> None:
        _send_json_error(self, 403, "disallowed method: PUT")

    def do_DELETE(self) -> None:
        _send_json_error(self, 403, "disallowed method: DELETE")

    def do_PATCH(self) -> None:
        _send_json_error(self, 403, "disallowed method: PATCH")

    def _handle(self, method: str) -> None:
        server = cast("_ProxyServer", self.server)
        state = server.state
        cfg = state.config

        if method == "GET" and urllib.parse.urlsplit(self.path).path == "/healthz":
            body = b'{"ok":true}'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        allowed, reason = validate_path(method, self.path, cfg.allowed_model)
        clean_target = _canonical_upstream_path(method, self.path, cfg.allowed_model) if allowed else None
        if not allowed or clean_target is None:
            _send_json_error(self, 403, f"disallowed model or path: {reason}")
            return

        is_generation = method == "POST"
        if is_generation:
            try:
                state.reserve_request()
            except BudgetExceededError as exc:
                _send_json_error(self, 429, str(exc))
                return

        body = b""
        if method == "POST":
            length = int(self.headers.get("Content-Length") or "0")
            body = self.rfile.read(length) if length > 0 else b""

        fwd_headers = {k: v for k, v in self.headers.items() if k.lower() not in _STRIP_REQUEST_HEADERS}
        fwd_headers["x-goog-api-key"] = cfg.upstream_api_key
        fwd_headers["Connection"] = "close"
        if method == "POST":
            fwd_headers["Content-Length"] = str(len(body))

        upstream_path = _prefix_path(cfg.upstream_base_url, clean_target)
        conn: http.client.HTTPConnection | None = None
        headers_sent = False
        try:
            conn = _open_upstream(cfg)
            conn.request(method, upstream_path, body=body if method == "POST" else None, headers=fwd_headers)
            resp = conn.getresponse()

            self.send_response(resp.status, resp.reason)
            saw_content_type = False
            for key, value in resp.getheaders():
                low = key.lower()
                if low in _STRIP_RESPONSE_HEADERS or low == "content-length":
                    continue
                if low == "content-type":
                    media = value.split(";", 1)[0].strip().lower()
                    if media not in {"application/json", "text/event-stream"}:
                        value = "application/octet-stream"
                    saw_content_type = True
                self.send_header(key, value)
            if not saw_content_type:
                self.send_header("Content-Type", "application/octet-stream")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Connection", "close")
            self.end_headers()
            headers_sent = True

            # Stream 16 KiB chunks immediately so SSE responses stay responsive
            # while keeping enough tail context to detect cumulative usageMetadata.
            tail = bytearray()
            last_usage = (0, 0)
            while True:
                chunk = resp.read(16_384)
                if not chunk:
                    break
                # deepcode ignore XSS: loopback Gemini API JSON/SSE proxy; Content-Type restricted and nosniff set
                self.wfile.write(chunk)
                self.wfile.flush()
                if is_generation:
                    tail.extend(chunk)
                    usage = extract_usage(bytes(tail))
                    if usage != (0, 0):
                        last_usage = usage
                    if len(tail) > 65_536:
                        del tail[:-16_384]
            if is_generation:
                state.record_usage(*last_usage)
        except (OSError, http.client.HTTPException) as exc:
            if not headers_sent and not self.wfile.closed:
                with contextlib.suppress(OSError):
                    _send_json_error(self, 502, f"upstream error: {exc}")
        finally:
            self.close_connection = True
            if conn is not None:
                conn.close()


def create_server(bind: str, port: int, config: ProxyConfig) -> _ProxyServer:
    """Create a configured `ThreadingHTTPServer` bound to `(bind, port)`."""
    return _ProxyServer((bind, port), ProxyState(config))


def _load_config() -> tuple[str, int, ProxyConfig]:
    api_key = os.environ.get("UPSTREAM_API_KEY", "").strip()
    if not api_key:
        print("error: UPSTREAM_API_KEY must be set on the host", file=sys.stderr)
        raise SystemExit(2)
    bind = os.environ.get("PROXY_BIND", "127.0.0.1")
    port = int(os.environ.get("PROXY_PORT", "18080"))
    cfg = ProxyConfig(
        upstream_api_key=api_key,
        upstream_base_url=os.environ.get("UPSTREAM_BASE_URL", "https://generativelanguage.googleapis.com"),
        allowed_model=os.environ.get("ALLOWED_MODEL", "gemini-4-neon-medium"),
        max_requests=int(os.environ.get("MAX_REQUESTS", "150")),
        max_usd=float(os.environ.get("MAX_USD", "5.0")),
        input_usd_per_m=float(os.environ.get("INPUT_USD_PER_M", "2.50")),
        output_usd_per_m=float(os.environ.get("OUTPUT_USD_PER_M", "15.00")),
        summary_path=os.environ.get("PROXY_SUMMARY_PATH") or None,
    )
    return bind, port, cfg


def main() -> None:
    bind, port, cfg = _load_config()
    server = create_server(bind, port, cfg)

    def _stop(_signum: int, _frame: Any) -> None:
        threading.Thread(target=server.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, _stop)
    signal.signal(signal.SIGINT, _stop)
    try:
        server.serve_forever()
    finally:
        server.state.write_summary()
        server.server_close()


if __name__ == "__main__":
    main()
