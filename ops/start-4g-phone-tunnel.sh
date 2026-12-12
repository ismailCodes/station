#!/usr/bin/env bash
# One-command Termux script for the dedicated 4G Android phone tunnel.
# Turns the 4G phone into a clean SOCKS5 mobile-data exit for PC Desktop Brave (:9222).
set -euo pipefail

PORT="${1:-${PORT:-10808}}"
LOG_DIR="${HOME}/.cache/station-4g-tunnel"
LOG_FILE="${LOG_DIR}/microsocks.log"
PID_FILE="${LOG_DIR}/microsocks.pid"
mkdir -p "$LOG_DIR"

echo "=== Station 4G Phone Tunnel (SOCKS5 :${PORT}) ==="

if ! command -v microsocks >/dev/null 2>&1; then
  echo "[1/3] Installing microsocks via Termux pkg..."
  pkg update -y >/dev/null 2>&1 || true
  pkg install -y microsocks
else
  echo "[1/3] microsocks already installed ($(command -v microsocks))."
fi

if command -v termux-wake-lock >/dev/null 2>&1; then
  echo "[2/3] Acquiring termux-wake-lock so 4G tunnel stays awake 24/7..."
  termux-wake-lock || true
else
  echo "[2/3] termux-wake-lock not found (skipping)."
fi

# Stop any prior microsocks listener on this port before starting cleanly
if [ -f "$PID_FILE" ]; then
  OLD_PID="$(cat "$PID_FILE" 2>/dev/null || true)"
  if [ -n "$OLD_PID" ] && kill -0 "$OLD_PID" 2>/dev/null; then
    kill "$OLD_PID" 2>/dev/null || true
    sleep 0.3
  fi
fi
pkill -f "microsocks.*-p[[:space:]]*${PORT}\b" 2>/dev/null || true

TS_IP=""
POCKET_DIR="${STATION_POCKET_DIR:-${HOME}/phone-station}"
if command -v tailscale >/dev/null 2>&1; then
  TS_IP="$(tailscale ip -4 2>/dev/null | head -n1 | tr -d '[:space:]' || true)"
elif [ -x "${POCKET_DIR}/tailscale/tailscale" ] && [ -S "${POCKET_DIR}/data/tailscale/tailscaled.sock" ]; then
  TS_IP="$("${POCKET_DIR}/tailscale/tailscale" --socket="${POCKET_DIR}/data/tailscale/tailscaled.sock" ip -4 2>/dev/null | head -n1 | tr -d '[:space:]' || true)"
fi

BIND_IP="${TUNNEL_BIND_IP:-${TS_IP:-127.0.0.1}}"
CRED_FILE="${HOME}/.station_4g_proxy.env"
ENV_USER="${PROXY_USER:-}"
ENV_PASS="${PROXY_PASS:-}"

_gen_secret() {
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import secrets; print(secrets.token_urlsafe(18))'
  elif command -v openssl >/dev/null 2>&1; then
    openssl rand -hex 12
  else
    dd if=/dev/urandom bs=24 count=1 2>/dev/null | od -An -tx1 | tr -d ' \n'
  fi
}

if [ "$BIND_IP" != "127.0.0.1" ]; then
  if [ -z "$ENV_USER" ] || [ -z "$ENV_PASS" ]; then
    if [ -f "$CRED_FILE" ]; then
      set -a
      # shellcheck disable=SC1090
      . "$CRED_FILE"
      set +a
    fi
  fi
  PROXY_USER="${ENV_USER:-${PROXY_USER:-}}"
  PROXY_PASS="${ENV_PASS:-${PROXY_PASS:-}}"
  if [ -z "$PROXY_USER" ] || [ -z "$PROXY_PASS" ]; then
    PROXY_USER="${PROXY_USER:-station4g}"
    PROXY_PASS="${PROXY_PASS:-$(_gen_secret)}"
    (
      umask 077
      cat > "$CRED_FILE" <<EOF
PROXY_USER=${PROXY_USER}
PROXY_PASS=${PROXY_PASS}
EOF
    )
    chmod 600 "$CRED_FILE"
  fi
  echo "[3/3] Starting authenticated microsocks -i ${BIND_IP} -p ${PORT} in background..."
  nohup microsocks -i "$BIND_IP" -p "$PORT" -u "$PROXY_USER" -P "$PROXY_PASS" >"$LOG_FILE" 2>&1 &
else
  PROXY_USER="$ENV_USER"
  PROXY_PASS="$ENV_PASS"
  if [ -n "$PROXY_USER" ] && [ -n "$PROXY_PASS" ]; then
    echo "[3/3] Starting authenticated local microsocks -i 127.0.0.1 -p ${PORT} in background..."
    nohup microsocks -i 127.0.0.1 -p "$PORT" -u "$PROXY_USER" -P "$PROXY_PASS" >"$LOG_FILE" 2>&1 &
  else
    echo "[3/3] Starting local-only microsocks -i 127.0.0.1 -p ${PORT} in background (USB ADB mode)..."
    nohup microsocks -i 127.0.0.1 -p "$PORT" >"$LOG_FILE" 2>&1 &
  fi
fi

NEW_PID=$!
echo "$NEW_PID" > "$PID_FILE"
sleep 0.5

if ! kill -0 "$NEW_PID" 2>/dev/null; then
  echo "[ERROR] microsocks failed to stay running. Log:" >&2
  tail -n 20 "$LOG_FILE" >&2 || true
  exit 1
fi

echo ""
echo "4G Phone SOCKS5 Tunnel is LIVE (PID ${NEW_PID})!"
echo "IMPORTANT: Turn OFF Wi-Fi on this phone and keep 4G/5G Mobile Data ON."
echo "  Bind Address     : ${BIND_IP}:${PORT}"
if [ "$BIND_IP" != "127.0.0.1" ]; then
  echo "  SOCKS5 Auth      : REQUIRED (user=${PROXY_USER}, creds in ${CRED_FILE})"
else
  echo "  SOCKS5 Auth      : Local-only loopback (use adb forward tcp:${PORT} tcp:${PORT})"
fi
if [ -n "$TS_IP" ]; then
  echo "  Tailscale IP     : ${TS_IP}:${PORT}"
else
  echo "  Tailscale IP     : <not detected> (using ${BIND_IP}:${PORT})"
fi
echo "  USB ADB option   : Run on PC -> adb forward tcp:${PORT} tcp:${PORT} (then use 127.0.0.1:${PORT})"
echo "  Log file         : ${LOG_FILE}"
