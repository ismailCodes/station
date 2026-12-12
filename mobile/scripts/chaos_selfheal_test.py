#!/usr/bin/env python3
"""
Phone Station v2 — Live Chaos & Self-Healing Verification Suite
Deliberately injects real faults and measures autonomous recovery without human intervention:
  1) SIGKILL (kill -9) on live mcp-gateway -> launchd respawn + phone auto-reconnect over WSS + live phone_status
  2) Break live Tailscale Funnel OAuth route -> verify 404 -> run watchdog.sh -> verify auto-restored 200 OK
  3) Truncated/corrupted oauth_state.json in isolated sandbox -> verify automatic .bak crash recovery
  4) Post-chaos live MCP phone_status + mac_station_status over permanent HTTPS
"""
import json
import os
import shutil
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
TS_HOST = os.environ.get("TS_HOST", "your-node.tailnet.ts.net")
PERM_BASE = os.environ.get("PERM_BASE", f"https://{TS_HOST}/phone-station")
MCP_URL = f"{PERM_BASE}/mcp"
SOCK = os.environ.get("TAILSCALE_SOCK", os.path.expanduser("~/.local/share/tailscale/tailscaled.sock"))
WATCHDOG = os.environ.get("WATCHDOG_SCRIPT", os.path.join(ROOT, "scripts", "watchdog.sh"))
OAUTH_FILE = os.environ.get("OAUTH_FILE", os.path.join(ROOT, "mcp-gateway", "state", "oauth_state.json"))


def http_get(url, timeout=8):
    try:
        with urllib.request.urlopen(url, timeout=timeout) as r:
            return r.status, r.read().decode("utf-8", "ignore")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "ignore")
    except Exception as e:
        return 0, str(e)


def get_gateway_pid():
    p = subprocess.run(["pgrep", "-f", "mcp-gateway/server.mjs"], capture_output=True, text=True)
    pids = [int(x) for x in p.stdout.split() if x.strip().isdigit()]
    return pids[0] if pids else None


def chaos_1_sigkill_gateway():
    print("\n=== CHAOS TEST 1: SIGKILL (kill -9) MCP GATEWAY ===")
    old_pid = get_gateway_pid()
    assert old_pid, "Gateway not running!"
    print(f"  Killing gateway PID {old_pid} with kill -9...")
    t0 = time.perf_counter()
    os.kill(old_pid, 9)

    new_pid = None
    gw_up_ms = None
    phone_back_ms = None
    for _ in range(80):
        time.sleep(0.25)
        cur = get_gateway_pid()
        if cur and cur != old_pid and new_pid is None:
            new_pid = cur
        st, body = http_get(f"{PERM_BASE}/health", timeout=4)
        if st == 200:
            if gw_up_ms is None:
                gw_up_ms = (time.perf_counter() - t0) * 1000
            h = json.loads(body)
            if h.get("connected_phones"):
                phone_back_ms = (time.perf_counter() - t0) * 1000
                print(f"  HEALED! New PID={new_pid} | Gateway up in {gw_up_ms:.0f}ms | Phone WSS reconnected in {phone_back_ms:.0f}ms | phones={h['connected_phones']}")
                return
    raise RuntimeError(f"Chaos 1 failed: new_pid={new_pid}, gw_up_ms={gw_up_ms}, phone_back_ms={phone_back_ms}")


def chaos_2_break_tailscale_funnel():
    print("\n=== CHAOS TEST 2: DELETE LIVE TAILSCALE FUNNEL OAUTH ROUTE ===")
    # Deliberately remove /.well-known/oauth-authorization-server route
    subprocess.run(
        ["tailscale", f"--socket={SOCK}", "funnel", "--set-path=/.well-known/oauth-authorization-server", "off"],
        check=True, capture_output=True, text=True,
    )
    time.sleep(0.8)
    st_broken, _ = http_get(f"https://{TS_HOST}/.well-known/oauth-authorization-server/phone-station")
    print(f"  After fault injection: GET /.well-known/oauth-authorization-server/phone-station -> HTTP {st_broken} (expected 404)")
    assert st_broken == 404, f"Expected 404 after removing route, got {st_broken}"

    # Run watchdog.sh (exact 60s launchd script) and verify autonomous healing
    t0 = time.perf_counter()
    subprocess.run([WATCHDOG], check=True)
    heal_ms = (time.perf_counter() - t0) * 1000
    st_healed, body = http_get(f"https://{TS_HOST}/.well-known/oauth-authorization-server/phone-station")
    assert st_healed == 200 and "phone-station/oauth/token" in body, f"Watchdog failed to restore route: {st_healed} {body}"

    # Confirm root / (:3000) and :8443 and :10000 are untouched
    fstatus = subprocess.run(["tailscale", f"--socket={SOCK}", "funnel", "status"], capture_output=True, text=True).stdout
    assert "http://127.0.0.1:3000" in fstatus and "http://127.0.0.1:3010" in fstatus and "http://127.0.0.1:4747" in fstatus
    print(f"  HEALED in {heal_ms:.0f}ms! Route restored -> HTTP {st_healed} (and existing /:3000, :8443, :10000 untouched!)")


def chaos_3_corrupt_oauth_backup_recovery():
    print("\n=== CHAOS TEST 3: CORRUPTED oauth_state.json -> AUTOMATIC .bak RECOVERY ===")
    tmp = tempfile.mkdtemp(prefix="ps_chaos3_")
    try:
        # Copy server.mjs into isolated sandbox dir
        shutil.copy(os.path.join(ROOT, "mcp-gateway", "server.mjs"), os.path.join(tmp, "server.mjs"))
        sdir = os.path.join(tmp, "state")
        os.makedirs(sdir, exist_ok=True)
        # Write corrupted primary JSON + valid .bak
        open(os.path.join(sdir, "oauth_state.json"), "w").write("{CORRUPTED_TRUNCATED_JSON")
        open(os.path.join(sdir, "oauth_state.json.bak"), "w").write(json.dumps({
            "clients": {"c_bak": {"client_id": "c_bak"}},
            "tokens": {"t_bak": {"client_id": "c_bak", "expires_at": 9999999999999}},
            "refreshTokens": {"r_bak": {"client_id": "c_bak"}},
        }))
        env = {**os.environ, "PORT": "19899", "PUBLIC_URL": "http://127.0.0.1:19899"}
        proc = subprocess.Popen(["node", os.path.join(tmp, "server.mjs")], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            recovered = False
            for _ in range(25):
                time.sleep(0.15)
                st, body = http_get("http://127.0.0.1:19899/health", timeout=2)
                if st == 200:
                    h = json.loads(body)
                    assert h["oauth_clients"] == 1 and h["oauth_tokens"] == 1, f"Did not recover from .bak: {h}"
                    recovered = True
                    print(f"  HEALED! Corrupted primary JSON bypassed -> recovered {h['oauth_clients']} client + {h['oauth_tokens']} token from .bak!")
                    break
            assert recovered, "Sandbox server did not start"
        finally:
            proc.terminate()
            proc.wait(timeout=5)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def chaos_4_post_chaos_live_e2e():
    print("\n=== CHAOS TEST 4: POST-CHAOS LIVE E2E (PHONE + MAC OVER PERMANENT HTTPS) ===")
    oauth = json.load(open(OAUTH_FILE))
    bearer = next(k for k, v in oauth["tokens"].items() if v.get("expires_at", 0) > time.time() * 1000)

    def mcp(tool, args):
        body = json.dumps({"jsonrpc": "2.0", "id": "ch4", "method": "tools/call", "params": {"name": tool, "arguments": args}}).encode()
        hdrs = {
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            "MCP-Protocol-Version": "2025-11-25",
            "Authorization": f"Bearer {bearer}",
            "Mcp-Session-Id": "chaos-verify",
        }
        t0 = time.perf_counter()
        with urllib.request.urlopen(urllib.request.Request(MCP_URL, data=body, headers=hdrs, method="POST"), timeout=20) as r:
            return json.loads(r.read().decode())["result"], (time.perf_counter() - t0) * 1000

    r_p, ms_p = mcp("phone_status", {})
    assert not r_p["isError"], f"phone_status failed: {r_p}"
    p = json.loads(r_p["content"][0]["text"])
    print(f"  phone_status ({ms_p:.0f}ms): online={p['phone_online']} ws={p['ws_connected']} a11y={p['a11y_connected']} pss={p['pss_mb']}MB")

    r_m, ms_m = mcp("mac_station_status", {})
    assert not r_m["isError"], f"mac_station_status failed: {r_m}"
    print(f"  mac_station_status ({ms_m:.0f}ms): OK")


if __name__ == "__main__":
    chaos_1_sigkill_gateway()
    chaos_2_break_tailscale_funnel()
    chaos_3_corrupt_oauth_backup_recovery()
    chaos_4_post_chaos_live_e2e()
    print("\nALL_4_SELF_HEALING_CHAOS_TESTS_PASSED!")
