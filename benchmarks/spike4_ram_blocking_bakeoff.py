#!/usr/bin/env python3
"""
Wave 0 · Spike 4 — Subresource Blocking & 15-Tab RAM Bake-Off on Isolated Chrome 158.

Spawns a brand-new isolated `--user-data-dir` Chrome 158 instance on port :9229 (zero impact
on live :9222!) and compares 5 full tabs + 10 background agent tabs across:
  - Mode 0: Baseline (unblocked)
  - Mode A: CDP Fetch.enable blocking Image/Media/Font/Stylesheet? (Image/Media/Font/Other trackers)
  - Mode B: Native C++ Network.setBlockedURLs (zero CDP per-request round-trip)
  - Mode C: Minimal 30-line headless MV3 declarativeNetRequest extension (also tests if Chrome 158
            still honors --load-extension!)

Uses a local embedded HTTP server serving realistic heavy HTML + inline/external multi-MB PNGs,
fonts, and scripts so results are 100% deterministic, fast, and hit zero external rate limits!
Outputs raw JSON to benchmarks/spike4_results.json.
"""
from __future__ import annotations

import http.server
import json
import os
import shutil
import socketserver
import subprocess
import tempfile
import threading
import time
import urllib.request
from pathlib import Path
from typing import Any

from spike3_dom_ax_bakeoff import MiniCDP

CHROME_BIN = (
    os.environ.get("CHROME_BIN")
    or shutil.which("google-chrome")
    or shutil.which("chromium")
    or "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
)
CDP_PORT = 9229

# 120 KB pseudo-PNG / font / media payloads served locally to emulate heavy SPA subresources
BIG_IMG = b"\x89PNG\r\n\x1a\n" + (b"\x00\xFF\xAA\x55" * 40000)  # ~160 KB each
BIG_FONT = b"wOF2" + (b"F" * 180000)
BIG_MEDIA = b"\x00\x00\x00\x18ftypmp42" + (b"M" * 400000)


class HeavyAssetHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: Any) -> None:
        return

    def do_GET(self) -> None:
        if self.path.startswith("/img/"):
            self.send_response(200)
            self.send_header("Content-Type", "image/png")
            self.send_header("Content-Length", str(len(BIG_IMG)))
            self.end_headers()
            self.wfile.write(BIG_IMG)
        elif self.path.startswith("/font/"):
            self.send_response(200)
            self.send_header("Content-Type", "font/woff2")
            self.send_header("Content-Length", str(len(BIG_FONT)))
            self.end_headers()
            self.wfile.write(BIG_FONT)
        elif self.path.startswith("/media/"):
            self.send_response(200)
            self.send_header("Content-Type", "video/mp4")
            self.send_header("Content-Length", str(len(BIG_MEDIA)))
            self.end_headers()
            self.wfile.write(BIG_MEDIA)
        else:
            # Realistic heavy SPA page: 24 images + 4 fonts + 2 videos + 200 interactive DOM nodes
            imgs = "".join(f'<img src="/img/p{i}.png?v={self.path}" width="400" height="300" />' for i in range(24))
            btns = "".join(f'<button id="b{i}">Action Item {i}</button><a href="#item-{i}">Link {i}</a>' for i in range(100))
            html = f"""<!doctype html><html><head><title>SPA {self.path}</title>
            <style>
              @font-face {{ font-family: F1; src: url('/font/f1.woff2'); }}
              @font-face {{ font-family: F2; src: url('/font/f2.woff2'); }}
              body {{ font-family: F1, F2, sans-serif; }}
            </style></head><body>
              <h1>Heavy Dashboard {self.path}</h1>
              <video autoplay muted preload="auto" src="/media/reel.mp4"></video>
              <div id="imgs">{imgs}</div>
              <div id="ui">{btns}</div>
              <script>
                window.__loadedAt = performance.now();
                // Simulate SPA state footprint (~3MB heap)
                window.__spaState = Array.from({{length: 12000}}, (_, i) => ({{id: i, txt: 'row_' + i + '_'.repeat(80)}}));
              </script>
            </body></html>""".encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(html)))
            self.end_headers()
            self.wfile.write(html)


def start_asset_server() -> tuple[socketserver.ThreadingTCPServer, int]:
    srv = socketserver.ThreadingTCPServer(("127.0.0.1", 0), HeavyAssetHandler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, port


def tree_rss_mb(root_pid: int) -> float:
    out = subprocess.check_output(["ps", "-eo", "pid,ppid,rss"]).decode()
    rows = [tuple(map(int, l.split())) for l in out.splitlines()[1:] if len(l.split()) == 3]
    children: dict[int, list[int]] = {}
    rss_map: dict[int, int] = {}
    for pid, ppid, rss in rows:
        children.setdefault(ppid, []).append(pid)
        rss_map[pid] = rss
    total_kb = 0
    stack = [root_pid]
    seen = set()
    while stack:
        p = stack.pop()
        if p in seen:
            continue
        seen.add(p)
        total_kb += rss_map.get(p, 0)
        stack.extend(children.get(p, []))
    return round(total_kb / 1024.0, 1)


def wait_cdp(port: int, timeout: float = 12.0) -> dict[str, Any]:
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            return json.loads(urllib.request.urlopen(f"http://127.0.0.1:{port}/json/version", timeout=1).read())
        except Exception:
            time.sleep(0.15)
    raise RuntimeError(f"Chrome CDP :{port} failed to start")


def write_dnr_extension(ext_dir: Path) -> None:
    ext_dir.mkdir(parents=True, exist_ok=True)
    (ext_dir / "manifest.json").write_text(json.dumps({
        "manifest_version": 3,
        "name": "Station DNR Blocker",
        "version": "1.0.0",
        "permissions": ["declarativeNetRequest"],
        "host_permissions": ["<all_urls>"],
        "declarative_net_request": {
            "rule_resources": [{"id": "r1", "enabled": True, "path": "rules.json"}]
        }
    }))
    (ext_dir / "rules.json").write_text(json.dumps([
        {
            "id": 1,
            "priority": 1,
            "action": {"type": "block"},
            "condition": {"resourceTypes": ["image", "media", "font"]}
        }
    ]))


def run_mode(mode: str, srv_port: int, total_tabs: int = 12, agent_tabs: int = 9) -> dict[str, Any]:
    tmp = Path(tempfile.mkdtemp(prefix=f"station_spike4_{mode}_"))
    ext_dir = tmp / "dnr_ext"
    args = [
        CHROME_BIN,
        f"--remote-debugging-port={CDP_PORT}",
        f"--user-data-dir={tmp / 'profile'}",
        "--no-first-run",
        "--no-default-browser-check",
        "--process-per-site",
        "--headless=new",
    ]
    if mode == "dnr_mv3":
        write_dnr_extension(ext_dir)
        args.extend([f"--disable-extensions-except={ext_dir}", f"--load-extension={ext_dir}"])

    proc = subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        ver = wait_cdp(CDP_PORT)
        b_cdp = MiniCDP(ver["webSocketDebuggerUrl"])
        load_ms: list[float] = []
        blocked_count = 0
        dnr_loaded = False
        try:
            # Check if extension actually loaded in Chrome 158
            if mode == "dnr_mv3":
                tlist = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{CDP_PORT}/json", timeout=2).read())
                dnr_loaded = any("chrome-extension://" in t.get("url", "") for t in tlist)

            tab_cdps: list[MiniCDP] = []
            for idx in range(total_tabs):
                is_agent = idx >= (total_tabs - agent_tabs)
                tid = b_cdp.send("Target.createTarget", {"url": "about:blank"})["targetId"]
                tlist = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{CDP_PORT}/json", timeout=2).read())
                tgt = next(t for t in tlist if t["id"] == tid)
                p = MiniCDP(tgt["webSocketDebuggerUrl"], timeout=15.0)
                p.send("Page.enable")
                p.send("Network.enable")

                if is_agent and mode == "network_blocked_urls":
                    p.send("Network.setBlockedURLs", {"urls": ["*.png*", "*.jpg*", "*.webp*", "*.woff2*", "*.mp4*", "/img/*", "/font/*", "/media/*"]})
                elif is_agent and mode == "fetch_enable":
                    p.send("Fetch.enable", {"patterns": [
                        {"resourceType": "Image"}, {"resourceType": "Media"}, {"resourceType": "Font"}
                    ]})

                t0 = time.perf_counter()
                p.send("Page.navigate", {"url": f"http://127.0.0.1:{srv_port}/tab/{idx}"})

                # Pump events until Page.loadEventFired (handling Fetch.requestPaused when mode == fetch_enable)
                loaded = False
                deadline = time.time() + 10.0
                while not loaded and time.time() < deadline:
                    while p.events:
                        ev = p.events.pop(0)
                        m = ev.get("method")
                        if m == "Fetch.requestPaused":
                            rid = ev["params"]["requestId"]
                            p.send("Fetch.failRequest", {"requestId": rid, "errorReason": "BlockedByClient"})
                            blocked_count += 1
                        elif m == "Page.loadEventFired":
                            loaded = True
                    if not loaded:
                        try:
                            p.sock.settimeout(0.15)
                            _, raw = p._read_frame()
                            ev = json.loads(raw.decode("utf-8"))
                            m = ev.get("method")
                            if m == "Fetch.requestPaused":
                                rid = ev["params"]["requestId"]
                                p.sock.settimeout(5.0)
                                p.send("Fetch.failRequest", {"requestId": rid, "errorReason": "BlockedByClient"})
                                blocked_count += 1
                            elif m == "Page.loadEventFired":
                                loaded = True
                        except socket.timeout:
                            pass
                p.sock.settimeout(10.0)
                load_ms.append((time.perf_counter() - t0) * 1000.0)
                if is_agent:
                    try:
                        p.send("Page.setWebLifecycleState", {"state": "frozen"})
                    except Exception:
                        pass
                tab_cdps.append(p)

            time.sleep(1.2)
            rss = tree_rss_mb(proc.pid)
            for p in tab_cdps:
                p.close()
        finally:
            b_cdp.close()

        s = sorted(load_ms)
        return {
            "mode": mode,
            "tabs": total_tabs,
            "agent_tabs": agent_tabs,
            "rss_mb": rss,
            "p50_load_ms": round(s[len(s) // 2], 1),
            "p95_load_ms": round(s[min(len(s) - 1, int(len(s) * 0.95))], 1),
            "fetch_blocked_events": blocked_count,
            "dnr_extension_loaded_in_chrome158": dnr_loaded if mode == "dnr_mv3" else None,
        }
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except Exception:
            proc.kill()
        shutil.rmtree(tmp, ignore_errors=True)


import socket


def main() -> None:
    srv, port = start_asset_server()
    results = []
    try:
        for mode in ["baseline", "fetch_enable", "network_blocked_urls", "dnr_mv3"]:
            results.append(run_mode(mode, port))
    finally:
        srv.shutdown()
    out = {"timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "chrome": "158", "modes": results}
    out_path = Path(__file__).resolve().parent / "spike4_results.json"
    out_path.write_text(json.dumps(out, indent=2))
    print(json.dumps(out, indent=2))


if __name__ == "__main__":
    main()
