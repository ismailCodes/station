#!/usr/bin/env bash
set -euo pipefail

# One-command remote build + wireless deploy for Station v3 Mobile APK & MCP Gateway
# Usage: ./ops/deploy-phone-ota.sh <PHONE_IP_OR_TAILSCALE_IP>

PHONE_IP="${1:-${PHONE_IP:-}}"
PHONE_PORT="${PHONE_ADB_PORT:-5555}"
PHONE_SSH_HOST="${PHONE_SSH_HOST:-}"
PHONE_HEALTH_URL="${PHONE_HEALTH_URL:-}"
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_DIR="$REPO_ROOT/mobile/android-app"
APK="$APP_DIR/app/build/outputs/apk/debug/app-debug.apk"

if [[ -z "$PHONE_IP" ]]; then
  echo "Usage: [PHONE_SSH_HOST=user@phone] [PHONE_HEALTH_URL=https://node.ts.net/phone-station/health] $0 <PHONE_IP_OR_TAILSCALE_IP>" >&2
  exit 1
fi

export JAVA_HOME="${JAVA_HOME:-/opt/homebrew/opt/openjdk@21/libexec/openjdk.jdk/Contents/Home}"
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Library/Android/sdk}"
export PATH="$JAVA_HOME/bin:$ANDROID_HOME/platform-tools:/opt/homebrew/bin:$PATH"

echo "[1/4] Running unit tests & building APK..."
(cd "$APP_DIR" && ./gradlew testDebugUnitTest assembleDebug --console=plain -q)

echo "[2/4] Connecting wireless ADB to ${PHONE_IP}:${PHONE_PORT}..."
adb connect "${PHONE_IP}:${PHONE_PORT}" >/dev/null

echo "[3/4] Streaming APK install wirelessly..."
adb -s "${PHONE_IP}:${PHONE_PORT}" install -r "$APK"

if [[ -n "$PHONE_SSH_HOST" ]]; then
  echo "[4/4] Syncing standalone MCP gateway to ${PHONE_SSH_HOST}..."
  scp -o ConnectTimeout=6 "$REPO_ROOT/mobile/mcp-gateway/server.mjs" "${PHONE_SSH_HOST}:~/phone-station/server.mjs"
  ssh -o ConnectTimeout=6 "$PHONE_SSH_HOST" '
    pkill -f "[n]ode.*phone-station/server\.mjs" || true
    sleep 0.5
    nohup ~/phone-station/run-gateway.sh >> ~/phone-station/gateway.log 2>&1 < /dev/null &
    echo $! > ~/phone-station/gateway.pid
  '
else
  echo "[4/4] Skipping Termux gateway sync (set PHONE_SSH_HOST=<ssh-host> to enable)."
fi

if [[ -n "$PHONE_HEALTH_URL" ]]; then
  sleep 2.5
  echo "Standalone Phone Gateway status:"
  curl -fsS "$PHONE_HEALTH_URL"
  echo ""
fi
