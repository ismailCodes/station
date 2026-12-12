#!/usr/bin/env python3
"""
Wave 0 · Spike 3 — DOM/AX Extraction & Trusted-Input Bake-Off on Live Chrome 158.

Compares on live Chrome (:9222) read-only pages + an ephemeral local test tab (React-like
controlled input + closed/open Shadow DOM + cross-origin/srcdoc iframe):
  - Baseline: current daemon/src/dom.rs build_snapshot_js (mutates [data-station-ref], O(N^2))
  - Candidate A/C: Native C++ CDP Accessibility.getFullAXTree + flattened OOPIFs + Rust-style
    in-memory incremental diff (ZERO JS injected into renderer, ZERO DOM mutations)
  - Candidate B: Page.createIsolatedWorld + WeakMap + MutationObserver (ZERO Main-World mutation)
  - Trusted-Input Test: JS el.click() vs CDP Input.dispatchMouseEvent (event.isTrusted)
  - Stealth Parity: checks Main-World descriptors (onbeforeunload, addEventListener),
    [data-station-ref] DOM mutation count, and Runtime.enable frame count.

Outputs raw JSON metrics to benchmarks/spike3_results.json.
"""
from __future__ import annotations

import base64
import hashlib
import json
import os
import secrets
import socket
import struct
import time
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

CDP_HTTP = "http://127.0.0.1:9222"


class MiniCDP:
    """Minimal zero-dep RFC 6455 CDP WebSocket client with frame/method instrumentation."""

    def __init__(self, ws_url: str, timeout: float = 10.0) -> None:
        p = urllib.parse.urlparse(ws_url)
        self.sock = socket.create_connection((p.hostname or "127.0.0.1", p.port or 9222), timeout=timeout)
        self.sock.settimeout(timeout)
        path = p.path + (f"?{p.query}" if p.query else "")
        key = base64.b64encode(secrets.token_bytes(16)).decode()
        req = (
            f"GET {path} HTTP/1.1\r\nHost: {p.hostname}:{p.port}\r\n"
            f"Upgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        self.sock.sendall(req.encode())
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise RuntimeError("WS handshake closed")
            buf += chunk
        if "101" not in buf.split(b"\r\n\r\n", 1)[0].splitlines()[0].decode("latin1"):
            raise RuntimeError("WS upgrade rejected")
        self.buf = buf.split(b"\r\n\r\n", 1)[1]
        self.next_id = 1
        self.events: list[dict[str, Any]] = []
        self.methods_sent: list[str] = []

    def close(self) -> None:
        try:
            self.sock.close()
        except Exception:
            pass

    def _recv_exact(self, n: int) -> bytes:
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise EOFError("WS closed")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def _read_frame(self) -> tuple[int, bytes]:
        while True:
            b1, b2 = self._recv_exact(2)
            fin = (b1 >> 7) & 1
            op = b1 & 0x0F
            masked = (b2 >> 7) & 1
            length = b2 & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._recv_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._recv_exact(8))[0]
            mask = self._recv_exact(4) if masked else b""
            payload = self._recv_exact(length)
            if masked:
                payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
            if op == 0x9:  # ping -> pong
                self._send_raw(0xA, payload)
                continue
            if op == 0x8:
                raise EOFError("WS close frame")
            if not fin:
                chunks = [payload]
                while not fin:
                    fb1, fb2 = self._recv_exact(2)
                    fin = (fb1 >> 7) & 1
                    flen = fb2 & 0x7F
                    if flen == 126:
                        flen = struct.unpack("!H", self._recv_exact(2))[0]
                    elif flen == 127:
                        flen = struct.unpack("!Q", self._recv_exact(8))[0]
                    chunks.append(self._recv_exact(flen))
                payload = b"".join(chunks)
            return op, payload

    def _send_raw(self, opcode: int, data: bytes) -> None:
        mask = secrets.token_bytes(4)
        n = len(data)
        hdr = bytearray([0x80 | opcode])
        if n < 126:
            hdr.append(0x80 | n)
        elif n < 65536:
            hdr.append(0x80 | 126)
            hdr.extend(struct.pack("!H", n))
        else:
            hdr.append(0x80 | 127)
            hdr.extend(struct.pack("!Q", n))
        hdr.extend(mask)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
        self.sock.sendall(bytes(hdr) + masked)

    def send(self, method: str, params: dict[str, Any] | None = None, session_id: str | None = None) -> dict[str, Any]:
        cid = self.next_id
        self.next_id += 1
        self.methods_sent.append(method)
        msg: dict[str, Any] = {"id": cid, "method": method}
        if params is not None:
            msg["params"] = params
        if session_id:
            msg["sessionId"] = session_id
        self._send_raw(0x1, json.dumps(msg).encode("utf-8"))
        while True:
            _, raw = self._read_frame()
            data = json.loads(raw.decode("utf-8"))
            if data.get("id") == cid:
                if "error" in data:
                    raise RuntimeError(f"CDP {method} error: {data['error']}")
                return data.get("result", {})
            self.events.append(data)


BASELINE_DOM_JS = r"""(() => {
  const vw = window.innerWidth || 1280, vh = window.innerHeight || 900;
  const isVisible = (el) => {
    if (!el || !(el instanceof Element)) return false;
    if (el.closest('[aria-hidden="true"], [hidden], template, script, style, noscript')) return false;
    const st = window.getComputedStyle(el);
    if (st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity) === 0) return false;
    const r = el.getBoundingClientRect();
    return r.width >= 2 && r.height >= 2;
  };
  const clean = (s, m = 110) => (s || '').replace(/\s+/g, ' ').trim().slice(0, m);
  const sel = 'a[href],button,input:not([type="hidden"]),textarea,select,summary,[contenteditable="true"],[role="button"],[role="link"],[role="tab"],[role="menuitem"],[role="checkbox"],[role="switch"],[role="combobox"],[role="searchbox"],[role="option"]';
  const candidates = [...document.querySelectorAll(sel)].filter(isVisible);
  const lines = [];
  let idx = 0;
  for (const el of candidates) {
    if (lines.length >= 200) break;
    const parentInteractive = el.parentElement?.closest('button, a[href], [role="button"], [role="link"]');
    if (parentInteractive && candidates.includes(parentInteractive)) continue;
    const label = clean(el.getAttribute('aria-label') || el.innerText || el.textContent || el.value || '');
    const tag = el.tagName.toLowerCase();
    if (!label && tag !== 'input' && tag !== 'textarea' && tag !== 'select' && !el.isContentEditable) continue;
    idx += 1;
    const r = el.getBoundingClientRect();
    lines.push(`[@e${idx}] ${el.getAttribute('role') || tag} "${label}" (${Math.round(r.x)},${Math.round(r.y)})`);
  }
  return { count: lines.length, text: lines.join('\n') };
})()"""

ISOLATED_WEAKMAP_JS = r"""(() => {
  if (!window.__stIso) {
    window.__stIso = { map: new WeakMap(), nextId: 1, seq: 0, lastMap: new Map() };
  }
  const S = window.__stIso;
  const vw = window.innerWidth || 1280, vh = window.innerHeight || 900;
  const sel = 'a[href],button,input:not([type="hidden"]),textarea,select,summary,[contenteditable="true"],[role="button"],[role="link"],[role="tab"],[role="menuitem"],[role="checkbox"],[role="switch"],[role="combobox"],[role="searchbox"],[role="option"]';
  const all = document.querySelectorAll(sel);
  const seenSet = new Set();
  const cur = new Map();
  const clean = (s, m = 110) => (s || '').replace(/\s+/g, ' ').trim().slice(0, m);
  let count = 0;
  for (let i = 0; i < all.length && count < 200; i++) {
    const el = all[i];
    if (el.closest('[aria-hidden="true"],[hidden],template,script,style,noscript')) continue;
    const r = el.getBoundingClientRect();
    if (r.width < 2 || r.height < 2) continue;
    const st = window.getComputedStyle(el);
    if (st.display === 'none' || st.visibility === 'hidden' || st.opacity === '0') continue;
    seenSet.add(el);
    const parentInt = el.parentElement?.closest('button,a[href],[role="button"],[role="link"]');
    if (parentInt && seenSet.has(parentInt)) continue;
    const label = clean(el.getAttribute('aria-label') || el.innerText || el.textContent || el.value || '');
    const tag = el.tagName.toLowerCase();
    if (!label && tag !== 'input' && tag !== 'textarea' && tag !== 'select' && !el.isContentEditable) continue;
    let id = S.map.get(el);
    if (!id) { id = S.nextId++; S.map.set(el, id); }
    const line = `[@e${id}] ${el.getAttribute('role') || tag} "${label}"`;
    cur.set(id, line);
    count++;
  }
  const added = [], removed = [];
  for (const [id, line] of cur.entries()) {
    if (S.lastMap.get(id) !== line) added.push(line);
  }
  for (const id of S.lastMap.keys()) {
    if (!cur.has(id)) removed.push(`-@e${id}`);
  }
  S.lastMap = cur;
  S.seq++;
  return {
    count,
    seq: S.seq,
    full_bytes: [...cur.values()].join('\n').length,
    diff_bytes: (added.join('\n') + removed.join('\n')).length,
    added_count: added.length,
    removed_count: removed.length,
    dom_mutations: document.querySelectorAll('[data-station-ref]').length
  };
})()"""

INTERACTIVE_AX_ROLES = {
    "button", "link", "textbox", "searchbox", "combobox", "listbox", "option",
    "checkbox", "radio", "switch", "tab", "menuitem", "menuitemcheckbox",
    "menuitemradio", "slider", "spinbutton", "treeitem", "gridcell",
}


def compress_ax_tree(nodes: list[dict[str, Any]], prev_map: dict[int, str], limit: int = 200) -> dict[str, Any]:
    cur: dict[int, str] = {}
    for n in nodes:
        if n.get("ignored"):
            continue
        role = (n.get("role") or {}).get("value", "")
        if role not in INTERACTIVE_AX_ROLES:
            continue
        bid = n.get("backendDOMNodeId")
        if not bid:
            continue
        name = ((n.get("name") or {}).get("value") or "").replace("\n", " ").strip()[:110]
        if not name and role not in ("textbox", "searchbox", "combobox", "checkbox", "switch"):
            continue
        cur[bid] = f"[@ax{bid}] {role} \"{name}\""
        if len(cur) >= limit:
            break
    added = [v for k, v in cur.items() if prev_map.get(k) != v]
    removed = [f"-@ax{k}" for k in prev_map if k not in cur]
    return {
        "count": len(cur),
        "total_ax_nodes": len(nodes),
        "full_bytes": len("\n".join(cur.values())),
        "diff_bytes": len("\n".join(added + removed)),
        "added_count": len(added),
        "removed_count": len(removed),
        "cur_map": cur,
    }


def pct(vals: list[float], p: float) -> float:
    s = sorted(vals)
    return round(s[min(len(s) - 1, int(len(s) * p))], 2)


def benchmark_live_page(target: dict[str, Any], iters: int = 8) -> dict[str, Any]:
    cdp = MiniCDP(target["webSocketDebuggerUrl"])
    try:
        # Prepare isolated world ONCE (no Runtime.enable!)
        ft = cdp.send("Page.getFrameTree")
        main_fid = ft["frameTree"]["frame"]["id"]
        iso = cdp.send("Page.createIsolatedWorld", {"frameId": main_fid, "worldName": "station_v3_iso", "grantUniveralAccess": True})
        iso_ctx = iso["executionContextId"]

        # Count child/OOPIF targets via Target.setAutoAttach(flatten=True)
        cdp.send("Target.setAutoAttach", {"autoAttach": True, "waitForDebuggerOnStart": False, "flatten": True})
        time.sleep(0.08)
        oopif_sessions = [
            ev["params"]["sessionId"]
            for ev in cdp.events
            if ev.get("method") == "Target.attachedToTarget"
            and ev.get("params", {}).get("targetInfo", {}).get("type") == "iframe"
        ]

        # 1. Baseline dom.rs (note: non-mutating copy on live user tab so we don't dirty live DOM!)
        base_ms, base_bytes, base_cnt = [], [], 0
        for _ in range(iters):
            t0 = time.perf_counter()
            r = cdp.send("Runtime.evaluate", {"expression": BASELINE_DOM_JS, "returnByValue": True})
            base_ms.append((time.perf_counter() - t0) * 1000.0)
            v = r["result"]["value"]
            base_cnt = v["count"]
            base_bytes.append(len(v["text"]))

        # 2. Candidate B: Isolated-World WeakMap + incremental diff
        iso_ms, iso_full_b, iso_diff_b, iso_cnt = [], [], [], 0
        for i in range(iters):
            t0 = time.perf_counter()
            r = cdp.send("Runtime.evaluate", {"expression": ISOLATED_WEAKMAP_JS, "contextId": iso_ctx, "returnByValue": True})
            iso_ms.append((time.perf_counter() - t0) * 1000.0)
            v = r["result"]["value"]
            iso_cnt = v["count"]
            iso_full_b.append(v["full_bytes"])
            if i > 0:
                iso_diff_b.append(v["diff_bytes"])

        # 3. Candidate C: Native C++ Accessibility.getFullAXTree + Rust-side diff (incl. OOPIF check!)
        ax_ms, ax_full_b, ax_diff_b, ax_cnt, ax_total_nodes = [], [], [], 0, 0
        prev_ax: dict[int, str] = {}
        for i in range(iters):
            t0 = time.perf_counter()
            res = cdp.send("Accessibility.getFullAXTree")
            comp = compress_ax_tree(res.get("nodes", []), prev_ax)
            ax_ms.append((time.perf_counter() - t0) * 1000.0)
            prev_ax = comp["cur_map"]
            ax_cnt = comp["count"]
            ax_total_nodes = comp["total_ax_nodes"]
            ax_full_b.append(comp["full_bytes"])
            if i > 0:
                ax_diff_b.append(comp["diff_bytes"])

        # Probe OOPIF AX visibility on attached iframes (if any)
        oopif_ax_nodes = 0
        for sid in oopif_sessions[:3]:
            try:
                ores = cdp.send("Accessibility.getFullAXTree", session_id=sid)
                oopif_ax_nodes += len(ores.get("nodes", []))
            except Exception:
                pass

        # Stealth / descriptor audit on Main World
        stealth = cdp.send("Runtime.evaluate", {
            "expression": """(() => ({
                webdriver: navigator.webdriver,
                dom_station_refs: document.querySelectorAll('[data-station-ref]').length,
                beforeunload_guard: Boolean(window.__stationBeforeUnloadGuard),
                addEventListener_native: Function.prototype.toString.call(window.addEventListener).includes('[native code]')
            }))()""",
            "returnByValue": True,
        })["result"]["value"]

        return {
            "title": target.get("title", "")[:50],
            "url": target.get("url", "")[:80],
            "oopif_sessions_attached": len(oopif_sessions),
            "oopif_ax_nodes_sampled": oopif_ax_nodes,
            "baseline_dom_rs": {"p50_ms": pct(base_ms, 0.5), "p95_ms": pct(base_ms, 0.95), "elements": base_cnt, "avg_bytes": round(sum(base_bytes)/len(base_bytes))},
            "candidate_b_iso_weakmap": {"p50_ms": pct(iso_ms, 0.5), "p95_ms": pct(iso_ms, 0.95), "elements": iso_cnt, "full_bytes": iso_full_b[0], "steady_diff_bytes": round(sum(iso_diff_b)/max(1, len(iso_diff_b)))},
            "candidate_c_native_ax": {"p50_ms": pct(ax_ms, 0.5), "p95_ms": pct(ax_ms, 0.95), "elements": ax_cnt, "raw_ax_nodes": ax_total_nodes, "full_bytes": ax_full_b[0], "steady_diff_bytes": round(sum(ax_diff_b)/max(1, len(ax_diff_b)))},
            "stealth_audit": stealth,
            "runtime_enable_frames_sent": sum(1 for m in cdp.methods_sent if m == "Runtime.enable"),
        }
    finally:
        cdp.close()


def run_synthetic_shadow_oopif_trusted_test() -> dict[str, Any]:
    """Spawns 1 ephemeral blank tab, tests Shadow DOM + iframe + event.isTrusted + CDP Input, then closes it."""
    ver = json.loads(urllib.request.urlopen(f"{CDP_HTTP}/json/version", timeout=3).read())
    b_cdp = MiniCDP(ver["webSocketDebuggerUrl"])
    tid = None
    try:
        tid = b_cdp.send("Target.createTarget", {"url": "about:blank"})["targetId"]
        targets = json.loads(urllib.request.urlopen(f"{CDP_HTTP}/json", timeout=3).read())
        tgt = next(t for t in targets if t["id"] == tid)
        p_cdp = MiniCDP(tgt["webSocketDebuggerUrl"])
        try:
            html = """<!doctype html><html><body>
              <button id="main-btn">Main Button</button>
              <input id="react-inp" type="text" placeholder="Reply here" />
              <div id="open-host"></div>
              <div id="closed-host"></div>
              <iframe id="sub-frame" srcdoc="<button id='if-btn'>Inside Iframe Button</button>"></iframe>
              <script>
                window.__events = [];
                document.getElementById('main-btn').addEventListener('click', e => window.__events.push({src:'main-btn', trusted: e.isTrusted}));
                const oh = document.getElementById('open-host').attachShadow({mode:'open'});
                oh.innerHTML = '<button id="sh-open">Open Shadow Button</button>';
                const ch = document.getElementById('closed-host').attachShadow({mode:'closed'});
                ch.innerHTML = '<button id="sh-closed">Closed Shadow Button</button>';
              </script>
            </body></html>"""
            p_cdp.send("Page.enable")
            ft = p_cdp.send("Page.getFrameTree")
            p_cdp.send("Page.setDocumentContent", {"frameId": ft["frameTree"]["frame"]["id"], "html": html})
            time.sleep(0.15)

            # Compare visibility across Baseline DOM vs Native AXTree!
            base_v = p_cdp.send("Runtime.evaluate", {"expression": BASELINE_DOM_JS, "returnByValue": True})["result"]["value"]
            ax_nodes = p_cdp.send("Accessibility.getFullAXTree").get("nodes", [])
            ax_names = [((n.get("name") or {}).get("value") or "") for n in ax_nodes if not n.get("ignored") and (n.get("role") or {}).get("value") == "button"]

            # Test JS click (untrusted) vs CDP Input.dispatchMouseEvent via backendDOMNodeId (trusted!)
            p_cdp.send("Runtime.evaluate", {"expression": "document.getElementById('main-btn').click()"})
            main_ax = next(n for n in ax_nodes if ((n.get("name") or {}).get("value") == "Main Button"))
            p_cdp.send("DOM.enable")
            box = p_cdp.send("DOM.getBoxModel", {"backendNodeId": main_ax["backendDOMNodeId"]})["model"]["content"]
            cx = (box[0] + box[2]) / 2.0
            cy = (box[1] + box[5]) / 2.0
            p_cdp.send("Input.dispatchMouseEvent", {"type": "mousePressed", "x": cx, "y": cy, "button": "left", "clickCount": 1})
            p_cdp.send("Input.dispatchMouseEvent", {"type": "mouseReleased", "x": cx, "y": cy, "button": "left", "clickCount": 1})
            evs = p_cdp.send("Runtime.evaluate", {"expression": "window.__events", "returnByValue": True})["result"]["value"]

            return {
                "baseline_sees_open_shadow": "Open Shadow Button" in base_v["text"],
                "baseline_sees_closed_shadow": "Closed Shadow Button" in base_v["text"],
                "baseline_sees_iframe": "Inside Iframe Button" in base_v["text"],
                "ax_sees_open_shadow": "Open Shadow Button" in ax_names,
                "ax_sees_closed_shadow": "Closed Shadow Button" in ax_names,
                "ax_sees_iframe": "Inside Iframe Button" in ax_names,
                "js_click_isTrusted": evs[0]["trusted"] if len(evs) > 0 else None,
                "cdp_input_isTrusted": evs[1]["trusted"] if len(evs) > 1 else None,
            }
        finally:
            p_cdp.close()
    finally:
        if tid:
            try:
                b_cdp.send("Target.closeTarget", {"targetId": tid})
            except Exception:
                pass
        b_cdp.close()


def main() -> None:
    targets = json.loads(urllib.request.urlopen(f"{CDP_HTTP}/json", timeout=3).read())
    pages = [t for t in targets if t.get("type") == "page" and t.get("url", "").startswith("http") and t.get("webSocketDebuggerUrl")]
    out = {
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "live_pages": [benchmark_live_page(p) for p in pages],
        "shadow_iframe_trusted_test": run_synthetic_shadow_oopif_trusted_test(),
    }
    out_path = Path(__file__).resolve().parent / "spike3_results.json"
    out_path.write_text(json.dumps(out, indent=2))
    print(json.dumps(out, indent=2))


if __name__ == "__main__":
    main()
