"""Unit tests for the host-side auth-injecting and budget-enforcing agy proxy."""

from __future__ import annotations

import importlib.util
import json
import sys
import threading
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import Any

import pytest

PROXY_PATH = Path(__file__).resolve().parent.parent / ".github" / "actions" / "agy-agent" / "llm_proxy.py"


def _load_proxy() -> Any:
    spec = importlib.util.spec_from_file_location("agy_llm_proxy", PROXY_PATH)
    assert spec is not None
    assert spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


def _start_upstream(handler_cls: type[BaseHTTPRequestHandler]) -> tuple[HTTPServer, str]:
    srv = HTTPServer(("127.0.0.1", 0), handler_cls)
    host, port = srv.server_address[:2]
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    return srv, f"http://{host}:{port}"


def _request(
    url: str, *, method: str = "GET", body: bytes | None = None, headers: dict[str, str] | None = None
) -> tuple[int, bytes]:
    req = urllib.request.Request(url, data=body, method=method, headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            return resp.status, resp.read()
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read()


def test_path_validation_allows_only_pinned_model() -> None:
    mod = _load_proxy()
    assert mod.validate_path("POST", "/v1beta/models/gemini-4-neon-medium:generateContent", "gemini-4-neon-medium")[0]
    assert mod.validate_path(
        "POST", "/v1/models/gemini-4-neon-medium:streamGenerateContent?alt=sse", "gemini-4-neon-medium"
    )[0]
    assert mod.validate_path("GET", "/v1beta/models", "gemini-4-neon-medium")[0]
    assert not mod.validate_path("POST", "/v1beta/models/gemini-4-neon-xhigh:generateContent", "gemini-4-neon-medium")[
        0
    ]
    assert not mod.validate_path("POST", "/v1beta/models/gemini-4-neon-medium:deleteModel", "gemini-4-neon-medium")[0]
    assert not mod.validate_path("POST", "/v1beta/models/../secrets:generateContent", "gemini-4-neon-medium")[0]
    assert not mod.validate_path("POST", "/v1beta/models/%2e%2e/secrets:generateContent", "gemini-4-neon-medium")[0]


def test_strip_key_query_removes_client_key_only() -> None:
    mod = _load_proxy()
    assert mod.strip_key_query("/v1beta/models/m:streamGenerateContent?key=evil&alt=sse") == (
        "/v1beta/models/m:streamGenerateContent?alt=sse"
    )
    assert mod.strip_key_query("/v1beta/models?KEY=evil") == "/v1beta/models"


def test_canonical_upstream_path_reconstructs_from_allowlist() -> None:
    mod = _load_proxy()
    assert (
        mod._canonical_upstream_path(
            "POST",
            "/v1beta/models/gemini-4-neon-medium:streamGenerateContent?key=evil&alt=sse&inject=1",
            "gemini-4-neon-medium",
        )
        == "/v1beta/models/gemini-4-neon-medium:streamGenerateContent?alt=sse"
    )
    assert (
        mod._canonical_upstream_path(
            "POST",
            "/v1beta/models/gemini-4-neon-medium:generateContent?alt=bogus&key=evil",
            "gemini-4-neon-medium",
        )
        == "/v1beta/models/gemini-4-neon-medium:generateContent"
    )
    assert mod._canonical_upstream_path("GET", "/v1beta/models?foo=bar", "gemini-4-neon-medium") == "/v1beta/models"
    assert (
        mod._canonical_upstream_path("POST", "/v1beta/models/other-model:generateContent", "gemini-4-neon-medium")
        is None
    )


def test_extract_usage_handles_sse_and_thoughts() -> None:
    mod = _load_proxy()
    sse = (
        b'data: {"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":10}}\n\n'
        b'data: {"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":25,"thoughtsTokenCount":15}}\n\n'
    )
    assert mod.extract_usage(sse) == (100, 40)


def test_proxy_strips_client_auth_injects_host_key_and_blocks_disallowed(tmp_path: Path) -> None:
    mod = _load_proxy()
    seen: list[dict[str, Any]] = []

    class _Upstream(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length") or "0")
            if length > 0:
                self.rfile.read(length)
            seen.append(
                {
                    "path": self.path,
                    "x_goog_api_key": self.headers.get("x-goog-api-key"),
                    "authorization": self.headers.get("authorization"),
                }
            )
            body = b'{"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5}}'
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    upstream, upstream_url = _start_upstream(_Upstream)
    summary_path = tmp_path / "summary.json"
    cfg = mod.ProxyConfig(
        upstream_api_key="real-secret-key",
        upstream_base_url=upstream_url,
        allowed_model="gemini-4-neon-medium",
        max_requests=5,
        max_usd=5.0,
        summary_path=str(summary_path),
    )
    proxy = mod.create_server("127.0.0.1", 0, cfg)
    port = proxy.server_address[1]
    thread = threading.Thread(target=proxy.serve_forever, daemon=True)
    thread.start()
    try:
        # /healthz works without touching upstream or budget.
        assert _request(f"http://127.0.0.1:{port}/healthz")[0] == 200
        assert proxy.state.requests == 0

        # Disallowed model is blocked with 403 and never reaches upstream.
        status, _ = _request(
            f"http://127.0.0.1:{port}/v1beta/models/other-model:generateContent",
            method="POST",
            body=b"{}",
        )
        assert status == 403
        assert seen == []

        # Allowed request strips spoofed headers and `?key=` and injects host key.
        status, _ = _request(
            f"http://127.0.0.1:{port}/v1beta/models/gemini-4-neon-medium:generateContent?key=spoofed&alt=json",
            method="POST",
            body=b"{}",
            headers={"x-goog-api-key": "spoofed", "Authorization": "Bearer evil"},
        )
        assert status == 200
        assert len(seen) == 1
        assert seen[0]["path"] == "/v1beta/models/gemini-4-neon-medium:generateContent?alt=json"
        assert seen[0]["x_goog_api_key"] == "real-secret-key"
        assert seen[0]["authorization"] is None
    finally:
        proxy.shutdown()
        proxy.state.write_summary()
        proxy.server_close()
        upstream.shutdown()
        upstream.server_close()

    summary = json.loads(summary_path.read_text())
    assert summary["requests"] == 1
    assert summary["input_tokens"] == 10
    assert summary["output_tokens"] == 5


def test_proxy_enforces_request_and_usd_caps() -> None:
    mod = _load_proxy()
    hits = 0

    class _Upstream(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def do_POST(self) -> None:
            nonlocal hits
            hits += 1
            length = int(self.headers.get("Content-Length") or "0")
            if length > 0:
                self.rfile.read(length)
            body = (
                b'data: {"candidates":[{"content":{"parts":[{"text":"hi"}]}}]}\n\n'
                b'data: {"usageMetadata":{"promptTokenCount":1000000,"candidatesTokenCount":100000}}\n\n'
            )
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    upstream, upstream_url = _start_upstream(_Upstream)
    cfg = mod.ProxyConfig(
        upstream_api_key="real-secret-key",
        upstream_base_url=upstream_url,
        allowed_model="gemini-4-neon-medium",
        max_requests=10,
        max_usd=1.0,
    )
    proxy = mod.create_server("127.0.0.1", 0, cfg)
    port = proxy.server_address[1]
    thread = threading.Thread(target=proxy.serve_forever, daemon=True)
    thread.start()
    try:
        url = f"http://127.0.0.1:{port}/v1beta/models/gemini-4-neon-medium:streamGenerateContent?alt=sse"
        status, payload = _request(url, method="POST", body=b"{}")
        assert status == 200
        assert b'"text":"hi"' in payload
        assert hits == 1

        # Request 2 is synchronously blocked because cost ($4.00) >= max_usd ($1.00).
        status, _ = _request(url, method="POST", body=b"{}")
        assert status == 429
        assert hits == 1
        assert proxy.state.blocked_requests == 1
    finally:
        proxy.shutdown()
        proxy.server_close()
        upstream.shutdown()
        upstream.server_close()

    # Request-count cap independently raises BudgetExceededError.
    req_state = mod.ProxyState(mod.ProxyConfig(upstream_api_key="k", max_requests=1, max_usd=100.0))
    req_state.reserve_request()
    with pytest.raises(mod.BudgetExceededError, match="budget exceeded"):
        req_state.reserve_request()


def test_proxy_restricts_content_type_and_sets_nosniff() -> None:
    mod = _load_proxy()

    class _HtmlUpstream(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def do_GET(self) -> None:
            body = b"<script>alert(1)</script>"
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    upstream, upstream_url = _start_upstream(_HtmlUpstream)
    cfg = mod.ProxyConfig(
        upstream_api_key="real-secret-key",
        upstream_base_url=upstream_url,
        allowed_model="gemini-4-neon-medium",
    )
    proxy = mod.create_server("127.0.0.1", 0, cfg)
    port = proxy.server_address[1]
    thread = threading.Thread(target=proxy.serve_forever, daemon=True)
    thread.start()
    try:
        req = urllib.request.Request(f"http://127.0.0.1:{port}/v1beta/models")
        with urllib.request.urlopen(req, timeout=5) as resp:
            assert resp.status == 200
            assert resp.headers.get("Content-Type") == "application/octet-stream"
            assert resp.headers.get("X-Content-Type-Options") == "nosniff"
    finally:
        proxy.shutdown()
        proxy.server_close()
        upstream.shutdown()
        upstream.server_close()
