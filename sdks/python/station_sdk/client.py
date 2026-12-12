"""Canonical Station v2 Python Client & Multi-Window LeasedWindow Context Manager.

Replaces fragmented client scripts (`station_v5.py`, `station_client.py`, `fast_opencli.py`)
with one contract-checked stdlib-only client supporting:
- Strict v2 Error Envelope (`fault_class`, `retryable`, `side_effect_uncertain`, `trace_id`, `page_validity`)
- Exclusive multi-window `LeasedWindow` with `ephemeral=True`, `read_only`, `auto_dismiss_dialogs=True`
- Deterministic bounds (`1440x960`), automatic `atexit`/`SIGTERM` cleanup, and zero `Page.handleJavaScriptDialog` spam
- First-class `run_recipe()`, `export_cookies()`, `telemetry_summary()`, `evolve_tune()`, `evolve_rollback()`
"""

from __future__ import annotations

import atexit
import json
import os
import signal
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional

DEFAULT_BASE_URL = "http://127.0.0.1:19826"


def default_token_path() -> Path:
    custom = os.environ.get("STATION_TOKEN_FILE", "").strip()
    if custom:
        return Path(custom)
    primary = Path.home() / ".station" / "station.token"
    if primary.exists():
        return primary
    legacy = Path.home() / ".flossi" / "station.token"
    if legacy.exists():
        return legacy
    return primary


def load_token(token_path: Optional[Path] = None) -> str:
    p = token_path or default_token_path()
    return p.read_text(encoding="utf-8").strip()


class StationError(RuntimeError):
    """Typed v2 wire error preserving idempotency & fault-class metadata."""

    def __init__(
        self,
        message: str,
        *,
        status_code: int = 0,
        code: str = "UNKNOWN",
        fault_class: str = "BAD_REQUEST",
        retryable: bool = False,
        side_effect_uncertain: bool = False,
        page_validity: str = "UNKNOWN",
        trace_id: Optional[str] = None,
        payload: Optional[Dict[str, Any]] = None,
    ) -> None:
        super().__init__(message)
        self.status_code = status_code
        self.code = code
        self.fault_class = fault_class
        self.retryable = retryable
        self.side_effect_uncertain = side_effect_uncertain
        self.page_validity = page_validity
        self.trace_id = trace_id
        self.payload = payload or {}


class StationClient:
    """Thread-safe, zero-dependency Station v2 HTTP client."""

    def __init__(
        self,
        base_url: Optional[str] = None,
        token: Optional[str] = None,
        agent_id: Optional[str] = None,
        default_timeout: float = 30.0,
    ) -> None:
        self.base_url = (base_url or os.environ.get("STATION_URL") or DEFAULT_BASE_URL).rstrip("/")
        self._token = token
        self.agent_id = agent_id
        self.default_timeout = default_timeout

    @property
    def token(self) -> str:
        if self._token is None:
            self._token = load_token()
        return self._token

    def request(
        self,
        method: str,
        path: str,
        body: Optional[Dict[str, Any]] = None,
        *,
        agent_id: Optional[str] = None,
        trace_id: Optional[str] = None,
        timeout: Optional[float] = None,
        auth: bool = True,
        raise_on_not_ok: bool = False,
    ) -> Dict[str, Any]:
        url = f"{self.base_url}{path}"
        headers: Dict[str, str] = {"Accept": "application/json"}
        if auth:
            headers["X-Station-Token"] = self.token
        eff_agent = agent_id or self.agent_id
        if eff_agent:
            headers["X-Station-Agent"] = eff_agent
        if trace_id:
            headers["X-Station-Trace-Id"] = trace_id
        data: Optional[bytes] = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            data = json.dumps(body).encode("utf-8")

        req = urllib.request.Request(url, data=data, headers=headers, method=method.upper())
        status = 0
        raw = ""
        try:
            with urllib.request.urlopen(req, timeout=timeout or self.default_timeout) as resp:
                status = resp.status
                raw = resp.read().decode("utf-8", errors="replace")
        except urllib.error.HTTPError as e:
            status = e.code
            raw = e.read().decode("utf-8", errors="replace")
        except Exception as e:
            raise StationError(
                f"Transport failure calling {method} {path}: {e}",
                status_code=0,
                code="TRANSIENT_TRANSPORT",
                fault_class="TRANSIENT_TRANSPORT",
                retryable=True,
                side_effect_uncertain=False,
            ) from e

        try:
            parsed = json.loads(raw) if raw else {}
        except json.JSONDecodeError:
            parsed = {"ok": False, "error": raw[:300]}

        if raise_on_not_ok and (status >= 400 or parsed.get("ok") is False):
            raise StationError(
                str(parsed.get("error") or f"HTTP {status} on {path}"),
                status_code=status,
                code=str(parsed.get("code") or f"HTTP_{status}"),
                fault_class=str(parsed.get("fault_class") or "BAD_REQUEST"),
                retryable=bool(parsed.get("retryable", False)),
                side_effect_uncertain=bool(parsed.get("side_effect_uncertain", False)),
                page_validity=str(parsed.get("page_validity") or "UNKNOWN"),
                trace_id=parsed.get("trace_id"),
                payload=parsed,
            )
        return parsed

    def ping(self) -> Dict[str, Any]:
        return self.request("GET", "/ping", auth=False, timeout=3.0)

    def health(self) -> Dict[str, Any]:
        return self.request("GET", "/health", auth=False, timeout=5.0)

    def doctor(self) -> Dict[str, Any]:
        return self.request("GET", "/doctor", timeout=10.0)

    def tabs(self) -> List[Dict[str, Any]]:
        r = self.request("GET", "/tabs")
        return list(r.get("tabs") or [])

    def windows(self) -> List[Dict[str, Any]]:
        r = self.request("GET", "/windows")
        return list(r.get("windows") or [])

    def leases(self) -> List[Dict[str, Any]]:
        r = self.request("GET", "/leases")
        return list(r.get("leases") or [])

    def eval_js(
        self,
        code: str,
        *,
        target_id: Optional[str] = None,
        session: Optional[str] = None,
        agent_id: Optional[str] = None,
        read_only: bool = False,
        timeout_ms: int = 20_000,
        raise_on_error: bool = True,
    ) -> Any:
        body: Dict[str, Any] = {
            "action": "exec",
            "code": code,
            "timeout": timeout_ms,
            "read_only": read_only,
        }
        if target_id:
            body["target_id"] = target_id
        if session:
            body["session"] = session
        resp = self.request(
            "POST",
            "/command",
            body,
            agent_id=agent_id,
            timeout=max(10.0, timeout_ms / 1000.0 + 5.0),
            raise_on_not_ok=raise_on_error,
        )
        return resp.get("data")

    def snapshot(
        self,
        *,
        target_id: Optional[str] = None,
        session: Optional[str] = None,
        agent_id: Optional[str] = None,
        viewport_only: bool = False,
    ) -> Dict[str, Any]:
        body: Dict[str, Any] = {"viewport_only": viewport_only}
        if target_id:
            body["target_id"] = target_id
        if session:
            body["session"] = session
        return self.request("POST", "/snapshot", body, agent_id=agent_id, raise_on_not_ok=True)

    def act(
        self,
        action: str,
        target: str,
        value: Optional[str] = None,
        *,
        target_id: Optional[str] = None,
        session: Optional[str] = None,
        agent_id: Optional[str] = None,
    ) -> Dict[str, Any]:
        body: Dict[str, Any] = {"action": action, "target": target}
        if value is not None:
            body["value"] = value
        if target_id:
            body["target_id"] = target_id
        if session:
            body["session"] = session
        return self.request("POST", "/act", body, agent_id=agent_id, raise_on_not_ok=True)

    def read(
        self,
        *,
        url: Optional[str] = None,
        target_id: Optional[str] = None,
        session: Optional[str] = None,
        agent_id: Optional[str] = None,
        max_chars: int = 40_000,
    ) -> Dict[str, Any]:
        body: Dict[str, Any] = {"max_chars": max_chars}
        if url:
            body["url"] = url
        if target_id:
            body["target_id"] = target_id
        if session:
            body["session"] = session
        return self.request("POST", "/read", body, agent_id=agent_id, raise_on_not_ok=True)

    def run_recipe(
        self,
        recipe_id: str,
        *,
        target_id: Optional[str] = None,
        session: Optional[str] = None,
        agent_id: Optional[str] = None,
    ) -> Dict[str, Any]:
        body: Dict[str, Any] = {"recipe_id": recipe_id}
        if target_id:
            body["target_id"] = target_id
        if session:
            body["session"] = session
        return self.request("POST", "/recipe/run", body, agent_id=agent_id)

    def export_cookies(self, domain: Optional[str] = None) -> List[Dict[str, Any]]:
        q = f"?domain={urllib.parse.quote(domain)}" if domain else ""
        resp = self.request("GET", f"/cookies/export{q}", raise_on_not_ok=True)
        return list(resp.get("cookies") or [])

    def telemetry_summary(self, hours: int = 24) -> Dict[str, Any]:
        return self.request("GET", f"/telemetry/summary?hours={hours}", raise_on_not_ok=True)

    def telemetry_anomalies(self, hours: int = 24) -> Dict[str, Any]:
        return self.request("GET", f"/telemetry/anomalies?hours={hours}", raise_on_not_ok=True)

    def evolve_tune(self, dry_run: bool = False) -> Dict[str, Any]:
        return self.request("POST", "/evolve/tune", {"dry_run": dry_run}, raise_on_not_ok=True)

    def evolve_rollback(self, ledger_id: int) -> Dict[str, Any]:
        return self.request("POST", "/evolve/rollback", {"ledger_id": ledger_id}, raise_on_not_ok=True)


_ACTIVE_WINDOWS: List["LeasedWindow"] = []
_HOOKS_INSTALLED = False


def _cleanup_active_windows() -> None:
    for win in list(_ACTIVE_WINDOWS):
        try:
            win.close()
        except Exception:
            pass


def _install_signal_hooks() -> None:
    global _HOOKS_INSTALLED
    if _HOOKS_INSTALLED:
        return
    _HOOKS_INSTALLED = True
    atexit.register(_cleanup_active_windows)
    for sig in (signal.SIGINT, signal.SIGTERM):
        prev = signal.getsignal(sig)

        def _handler(signum, frame, _prev=prev):
            _cleanup_active_windows()
            if callable(_prev):
                _prev(signum, frame)
            raise SystemExit(128 + signum)

        try:
            signal.signal(sig, _handler)
        except Exception:
            pass


class LeasedWindow:
    """Dedicated multi-window Chrome lease with deterministic bounds, daemon-side
    event dialog healing, read-only enforcement, and guaranteed cleanup on exit.
    """

    def __init__(
        self,
        agent_id: str,
        *,
        url: str = "about:blank",
        width: int = 1440,
        height: int = 960,
        ttl_ms: int = 300_000,
        read_only: bool = False,
        ephemeral: bool = True,
        isolated: bool = False,
        auto_dismiss_dialogs: bool = True,
        client: Optional[StationClient] = None,
    ) -> None:
        self.agent_id = agent_id
        self.url = url
        self.width = width
        self.height = height
        self.ttl_ms = ttl_ms
        self.read_only = read_only
        self.ephemeral = ephemeral
        self.isolated = isolated
        self.auto_dismiss_dialogs = auto_dismiss_dialogs
        self.client = client or StationClient(agent_id=agent_id)
        self.target_id: Optional[str] = None
        self.window_id: Optional[int] = None
        self.lease_id: Optional[str] = None
        self._closed = False

    def open(self) -> "LeasedWindow":
        _install_signal_hooks()
        resp = self.client.request(
            "POST",
            "/windows/new",
            {
                "url": self.url,
                "width": self.width,
                "height": self.height,
                "agent_id": self.agent_id,
                "ttl_ms": self.ttl_ms,
                "read_only": self.read_only,
                "ephemeral": self.ephemeral,
                "isolated": self.isolated,
                "auto_dismiss_dialogs": self.auto_dismiss_dialogs,
            },
            agent_id=self.agent_id,
            raise_on_not_ok=True,
        )
        self.target_id = (resp.get("target") or {}).get("id")
        self.window_id = resp.get("window_id")
        self.lease_id = (resp.get("lease") or {}).get("lease_id")
        if self.window_id is not None:
            try:
                self.client.request(
                    "POST",
                    "/windows/bounds",
                    {
                        "window_id": self.window_id,
                        "width": self.width,
                        "height": self.height,
                        "agent_id": self.agent_id,
                    },
                    agent_id=self.agent_id,
                )
            except Exception:
                pass
        _ACTIVE_WINDOWS.append(self)
        return self

    def navigate(self, url: str, wait_sec: float = 0.0) -> Dict[str, Any]:
        resp = self.client.request(
            "POST",
            "/navigate",
            {"url": url, "target_id": self.target_id, "agent_id": self.agent_id},
            agent_id=self.agent_id,
            raise_on_not_ok=True,
        )
        if wait_sec > 0:
            time.sleep(wait_sec)
        return resp

    def eval_js(self, code: str, *, read_only: Optional[bool] = None, timeout_ms: int = 20_000) -> Any:
        eff_ro = self.read_only if read_only is None else read_only
        return self.client.eval_js(
            code,
            target_id=self.target_id,
            agent_id=self.agent_id,
            read_only=eff_ro,
            timeout_ms=timeout_ms,
        )

    def run_recipe(self, recipe_id: str) -> Dict[str, Any]:
        return self.client.run_recipe(recipe_id, target_id=self.target_id, agent_id=self.agent_id)

    def snapshot(self, viewport_only: bool = False) -> Dict[str, Any]:
        return self.client.snapshot(
            target_id=self.target_id, agent_id=self.agent_id, viewport_only=viewport_only
        )

    def act(self, action: str, target: str, value: Optional[str] = None) -> Dict[str, Any]:
        return self.client.act(
            action, target, value, target_id=self.target_id, agent_id=self.agent_id
        )

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        if self in _ACTIVE_WINDOWS:
            _ACTIVE_WINDOWS.remove(self)
        if not self.target_id:
            return
        try:
            self.client.request(
                "POST",
                "/leases/release",
                {
                    "agent_id": self.agent_id,
                    "target_id": self.target_id,
                    "close_window": True,
                },
                agent_id=self.agent_id,
                timeout=8.0,
            )
        except Exception:
            pass

    def __enter__(self) -> "LeasedWindow":
        return self.open()

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()
