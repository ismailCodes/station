#!/usr/bin/env python3
"""status.py — Health and latency check for local Station and optional OpenCLI daemons."""

import json
import os
import time
from pathlib import Path
import urllib.request
import urllib.error

STATION_PORT = int(os.environ.get("STATION_PORT", "19826"))


def check_station() -> dict:
    token_file = Path(os.environ.get("STATION_TOKEN_FILE", str(Path.home() / ".flossi" / "station.token")))
    token = token_file.read_text().strip() if token_file.exists() else ""
    url = f"http://127.0.0.1:{STATION_PORT}/status"

    t0 = time.time()
    try:
        req = urllib.request.Request(url, headers={"X-Station-Token": token})
        with urllib.request.urlopen(req, timeout=2.0) as resp:
            data = json.loads(resp.read().decode())
            rtt = (time.time() - t0) * 1000.0
            val = data.get("data") or {}
            return {
                "name": "Station Daemon (Rust CDP)",
                "status": "ONLINE 🟢",
                "port": STATION_PORT,
                "latency_ms": round(rtt, 2),
                "title": val.get("title", "N/A"),
                "url": val.get("url", "N/A"),
            }
    except Exception as e:
        return {
            "name": "Station Daemon (Rust CDP)",
            "status": "OFFLINE 🔴",
            "port": STATION_PORT,
            "error": str(e),
        }

def check_opencli() -> dict:
    t0 = time.time()
    try:
        req = urllib.request.Request("http://127.0.0.1:19825/command", data=b'{"id":"ping","action":"ping"}', headers={
            "Content-Type": "application/json",
            "X-OpenCLI": "1"
        })
        with urllib.request.urlopen(req, timeout=1.5) as resp:
            rtt = (time.time() - t0) * 1000.0
            return {"name": "OpenCLI Daemon", "status": "ONLINE 🟢", "port": 19825, "latency_ms": round(rtt, 2)}
    except Exception:
        return {"name": "OpenCLI Daemon", "status": "STANDBY / OFFLINE ⚪", "port": 19825}

def main():
    print("=" * 68)
    print(" ⚡ STATION SUBSYSTEM TELEMETRY")
    print("=" * 68)

    checks = [
        check_station(),
        check_opencli(),
    ]

    for c in checks:
        print(f"• {c['name']:<35} : {c['status']}")
        if "latency_ms" in c:
            print(f"  └─ Latency: {c['latency_ms']} ms | Port: {c.get('port')}")
        if "title" in c and c['title'] != 'N/A':
            print(f"  └─ Active Target: {c['title'][:55]}")
        if "error" in c and "ONLINE" not in c['status'] and "READY" not in c['status'] and "ACTIVE" not in c['status']:
            print(f"  └─ Notice: {c['error'][:60]}")

    print("=" * 68)

if __name__ == "__main__":
    main()
