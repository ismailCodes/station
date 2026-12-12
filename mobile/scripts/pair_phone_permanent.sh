#!/usr/bin/env bash
set -euo pipefail
# One-time USB pairing: points Phone Station APK permanently to wss://<your-node>.ts.net/phone-station/ws/device
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SERIAL="${1:-${ADB_SERIAL:-}}"
ADB=(adb)
if [[ -n "$SERIAL" ]]; then
  ADB+=(-s "$SERIAL")
fi
PUBLIC_URL="${PUBLIC_URL:-https://your-node.tailnet.ts.net/phone-station}"
WSS_URL="${WSS_URL:-${PUBLIC_URL/https:\/\//wss:\/\/}/ws/device}"
TOKEN_FILE="${DEVICE_TOKEN_PATH:-${ROOT}/mcp-gateway/state/device.token}"
TOKEN="$(tr -d '\r\n' < "$TOKEN_FILE")"

"${ADB[@]}" forward tcp:19827 tcp:19827
"${ADB[@]}" shell am start -n dev.phonestation.v2/dev.phonestation.v2.MainActivity >/dev/null
sleep 1.5
curl -sf -X POST http://127.0.0.1:19827/config \
  -H "Content-Type: application/json" \
  -d "{\"gateway_url\":\"${WSS_URL}\",\"device_token\":\"${TOKEN}\"}"
echo ""
sleep 2.0
curl -sf "${PUBLIC_URL%/}/health"
echo ""
